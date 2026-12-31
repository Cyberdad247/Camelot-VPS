#!/usr/bin/env bash
# Tests redeploy-hub.sh against a pretend systemd, so it is safe to run anywhere.

set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
export WORK
export CAMELOT_BACKUP_DIR="$WORK/backup" CAMELOT_LOCK_FILE="$WORK/lock"
export CAMELOT_READY_SECONDS=2 CAMELOT_SETTLE_SECONDS=0
export PATH="$WORK/stubs:$PATH"
TOKEN="a-long-random-secret-for-tests"
SENTINEL_KEY="$(printf 'a%.0s' {1..64})"
VFS_KEY="$(printf 'b%.0s' {1..64})"
LEDGER_KEY="$(printf 'c%.0s' {1..64})"
export SENTINEL_KEY VFS_KEY LEDGER_KEY
passed=0

# A program's text decides how it behaves: good, crash, loop, unready, fade or hang.
write_systemctl_stub() {
    cat > "$WORK/stubs/systemctl" <<'STUB'
#!/usr/bin/env bash
unit="$WORK/units/${*: -1}"; unit="${unit%.service}"
case "$1" in
show)
    [[ -d "$unit" ]] || { [[ "$3" == LoadState ]] && echo not-found; exit 0; }
    [[ "$3" != MainPID || ! -f "$unit/loop" ]] || echo "$RANDOM$RANDOM" > "$unit/MainPID"
    cat "$unit/$3" 2>/dev/null ;;
restart)
    echo "restart $(basename "$unit")" >> "$WORK/log"
    rm -f "$unit/loop" "$unit/fade"; echo "$RANDOM" > "$unit/MainPID"; echo active > "$unit/ActiveState"
    case "$(cat "$unit/program/"*)" in
    good*) echo 200 ;; unready*) echo 503 ;;
    loop*) touch "$unit/loop"; echo 200 ;;
    fade*) touch "$unit/fade"; echo 200 ;;
    hang*) echo 000; kill -"$TEST_SIGNAL" -- "-$(ps -o pgid= $$ | tr -d ' ')" ;;
    *) echo 000 ;;
    esac > "$unit/code" ;;
esac
STUB
}

write_other_stubs() {
    cat > "$WORK/stubs/curl" <<'STUB'
#!/usr/bin/env bash
port="$(sed -E 's/.*127.0.0.1:([0-9]+).*/\1/' <<< "$*")"
unit="$(cat "$WORK/ports/$port" 2>/dev/null)"
code="$(cat "$WORK/units/$unit/code" 2>/dev/null || echo 000)"
if [[ "$*" == *http_code* ]]; then
    printf '%s' "$code"
    [[ ! -f "$WORK/units/$unit/fade" ]] || echo 503 > "$WORK/units/$unit/code"
    exit
fi
[[ "$code" != 000 ]] || exit 7
case "$unit" in
sentinel) echo "{\"status\":\"ready\",\"publicKey\":\"$SENTINEL_KEY\"}" ;;
vfs-guardian) echo "{\"attestationSigner\":\"$VFS_KEY\"}" ;;
receipt-service) echo "{\"signerPublicKey\":\"$LEDGER_KEY\"}" ;;
esac
STUB
    cat > "$WORK/stubs/cargo" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$WORK/log"; mkdir -p "$CARGO_TARGET_DIR/release"; shift 2
while (($#)); do cp "$WORK/new/$2" "$CARGO_TARGET_DIR/release/$2"; shift 2; done
STUB
    printf '#!/usr/bin/env bash\nexec "$@"\n' > "$WORK/stubs/sudo"
}

# add_service <name> <program> <port> <settings...>
add_service() {
    local name="$1" program="$2" port="$3" unit="$WORK/units/$1"
    shift 3
    mkdir -p "$unit/program" "$WORK/ports" "$WORK/new"
    echo "good old" > "$unit/program/$program"
    echo "good new" > "$WORK/new/$program"
    echo loaded > "$unit/LoadState"; echo active > "$unit/ActiveState"
    echo 200 > "$unit/code"; echo 1 > "$unit/MainPID"; echo "$name" > "$WORK/ports/$port"
    echo "{ path=$unit/program/$program ; argv[]=$unit/program/$program ; }" > "$unit/ExecStart"
    echo "RUST_LOG=info CAMELOT_GIDEON_TOKEN=overridden-by-the-settings-file" > "$unit/Environment"
    echo "$unit/env (ignore_errors=yes)" > "$unit/EnvironmentFiles"
    printf '%s\n' "$@" > "$unit/env"
}

fresh_hub() {
    rm -rf "$WORK/units" "$WORK/ports" "$WORK/new" "$WORK/backup" "$WORK/repo" "$WORK/log"
    mkdir -p "$WORK/repo/infra/scripts"
    cp "$HERE/redeploy-hub.sh" "$WORK/repo/infra/scripts/"
    git -C "$WORK/repo" init --quiet
    git -C "$WORK/repo" -c user.name=t -c user.email=t@t -c commit.gpgsign=false \
        commit --quiet --allow-empty -m test
    add_service receipt-service receipt-service 3001
    add_service sentinel sentinel 3002 "CAMELOT_SENTINEL_TOKEN=$TOKEN"
    add_service vfs-guardian vfs-guardian 3003 "CAMELOT_VFS_TOKEN=\"$TOKEN\"" \
        "CAMELOT_SENTINEL_PUBLIC_KEY=$SENTINEL_KEY"
    add_service shadowd camelot-shadowd 4190 "CAMELOT_SHADOW_TOKEN=$TOKEN" "CAMELOT_SENTINEL_TOKEN=$TOKEN"
    add_service gideon gideon 3011 "CAMELOT_GIDEON_TOKEN=$TOKEN" \
        "CAMELOT_RECEIPT_PUBLIC_KEY=$LEDGER_KEY" "CAMELOT_VFS_PUBLIC_KEY=$VFS_KEY"
}

run() {
    status=0
    # Its own process group, so a test can interrupt it the way Ctrl+C does.
    output="$(setsid --wait "$WORK/repo/infra/scripts/redeploy-hub.sh" "$@" 2>&1)" || status=$?
}

program() { cat "$WORK/units/$1/program/"*; }

# expect <description> <command...>
expect() {
    local what="$1"
    shift
    if "$@"; then passed=$((passed + 1)); return; fi
    printf 'FAILED: %s\nexit status %s, output:\n%s\n' "$what" "$status" "$output" >&2
    exit 1
}
has() { [[ "$output" == *"$1"* ]]; }
lacks() { [[ "$output" != *"$1"* ]]; }

test_check_changes_nothing() {
    fresh_hub
    run check
    expect "a healthy hub passes" test "$status" = 0
    expect "missing services are named" has "SKIP  node-agent: not installed"
    expect "installed services are listed" has "OK    gideon"
    expect "nothing ran" test ! -e "$WORK/log"
}

test_settings_stop_the_deploy() {
    fresh_hub
    printf '%s\n' "CAMELOT_GIDEON_TOKEN=replace-with-at-least-24-random-characters" \
        "CAMELOT_RECEIPT_PUBLIC_KEY=$VFS_KEY" "CAMELOT_VFS_PUBLIC_KEY=" > "$WORK/units/gideon/env"
    echo "CAMELOT_SENTINEL_TOKEN=hunter2-short" > "$WORK/units/sentinel/env"
    run deploy
    expect "deploy refuses" test "$status" = 1
    expect "placeholder token" has "CAMELOT_GIDEON_TOKEN must be a random secret"
    expect "short token" has "CAMELOT_SENTINEL_TOKEN must be a random secret"
    expect "wrong key" has "CAMELOT_RECEIPT_PUBLIC_KEY does not match the running service, which reports $LEDGER_KEY"
    expect "missing key" has "CAMELOT_VFS_PUBLIC_KEY must be 64 hex characters; the running service reports $VFS_KEY"
    expect "secrets are not printed" lacks hunter2
    expect "nothing ran" test ! -e "$WORK/log"
}

test_ledger_port_used_by_something_else() {
    fresh_hub
    echo bifrost > "$WORK/ports/3001"
    run check gideon
    expect "refuses an unchecked key" test "$status" = 1
    expect "says why" has "did not report its key"
}

test_deploy_then_rollback() {
    fresh_hub
    run deploy
    expect "deploy works" test "$status" = 0
    expect "sentinel first" test "$(sed -n 2p "$WORK/log")" = "restart sentinel"
    expect "four restarts" test "$(grep -c restart "$WORK/log")" = 4
    expect "new program" test "$(program shadowd)" = "good new"
    run deploy
    expect "a second deploy changes nothing" test "$(grep -c restart "$WORK/log")" = 4
    run rollback shadowd
    expect "rollback works" test "$status" = 0
    expect "old program" test "$(program shadowd)" = "good old"
    expect "others keep the new one" test "$(program gideon)" = "good new"
}

test_bad_version_is_undone() {
    local kind
    for kind in crash loop unready fade; do
        fresh_hub
        echo "$kind" > "$WORK/new/vfs-guardian"
        run deploy
        expect "$kind: deploy fails" test "$status" = 1
        expect "$kind: old one is back" test "$(program vfs-guardian)" = "good old"
        expect "$kind: old one runs" test "$(cat "$WORK/units/vfs-guardian/code")" = 200
        expect "$kind: later services untouched" test "$(program gideon)" = "good old"
        expect "$kind: earlier services keep the update" test "$(program sentinel)" = "good new"
    done
}

test_interrupted_deploy_is_undone() {
    local signal
    for signal in INT TERM HUP; do
        fresh_hub
        echo hang > "$WORK/new/gideon"
        TEST_SIGNAL="$signal" run deploy gideon
        expect "$signal: reports failure" test "$status" != 0
        expect "$signal: stops at once, not at the time limit" lacks "did not start properly"
        expect "$signal: old one is back" test "$(program gideon)" = "good old"
        expect "$signal: old one runs" test "$(cat "$WORK/units/gideon/code")" = 200
    done
}

test_one_run_at_a_time() {
    fresh_hub
    touch "$WORK/lock"
    exec 8< "$WORK/lock"
    flock 8
    run deploy
    expect "a second deploy is refused" has "another deploy or rollback is running"
    run rollback gideon
    expect "so is a rollback" has "another deploy or rollback is running"
    expect "nothing ran" test ! -e "$WORK/log"
    run check
    expect "check still works" test "$status" = 0
    exec 8<&-
    run deploy
    expect "deploy works afterwards" test "$status" = 0
}

test_not_ready_before_is_allowed() {
    fresh_hub
    echo 503 > "$WORK/units/shadowd/code"
    echo unready > "$WORK/new/camelot-shadowd"
    run deploy shadowd
    expect "deploy works" test "$status" = 0
    expect "says so" has "reports not ready (503), as before"
}

test_services_it_must_not_touch() {
    fresh_hub
    echo inactive > "$WORK/units/gideon/ActiveState"
    echo "{ path=/usr/bin/node ; argv[]=node server.js ; }" > "$WORK/units/sentinel/ExecStart"
    run deploy gideon sentinel
    expect "nothing to update" test "$status" = 1
    expect "stopped" has "gideon: installed but stopped"
    expect "other program" has "does not run a program named sentinel"
    run deploy bifrost
    expect "unknown service" has "unknown service: bifrost"
    run rollback gideon
    expect "no saved version" has "no saved version of gideon"
    run rollback
    expect "rollback needs names" has "name the services"
    expect "nothing ran" test ! -e "$WORK/log"
}

mkdir -p "$WORK/stubs"
write_systemctl_stub
write_other_stubs
chmod +x "$WORK/stubs/"*
for name in $(declare -F | sed -n 's/^declare -f \(test_.*\)/\1/p'); do
    "$name"
done
echo "All $passed checks passed"
