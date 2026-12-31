#!/usr/bin/env bash
# Rebuilds hub services from this checkout and swaps them in one at a time.
# A service that does not come back gets its old version back, and the run stops.
# Only programs are replaced: unit files, settings and data are left alone.
# Guide: docs/runbooks/hub-redeploy.md

set -euo pipefail

BACKUP_DIR="${CAMELOT_BACKUP_DIR:-/var/lib/camelot/redeploy}"
LOCK_FILE="${CAMELOT_LOCK_FILE:-/run/camelot-redeploy.lock}"
READY_SECONDS="${CAMELOT_READY_SECONDS:-30}"
# Longer than RestartSec in the unit files, so a crash loop shows up.
SETTLE_SECONDS="${CAMELOT_SETTLE_SECONDS:-4}"
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# Services others depend on come first.
SERVICES=(sentinel vfs-guardian node-agent cloudbrain-broker shadowd gideon)
declare -A PACKAGE=([shadowd]=camelot-shadowd)
declare -A PORT_SETTING=(
    [vfs-guardian]=CAMELOT_VFS_PORT [node-agent]=CAMELOT_NODE_AGENT_PORT
    [cloudbrain-broker]=CAMELOT_CLOUDBRAIN_PORT [shadowd]=CAMELOT_SHADOW_PORT
    [gideon]=CAMELOT_GIDEON_PORT
)
declare -A DEFAULT_PORT=(
    [sentinel]=3002 [vfs-guardian]=3003 [node-agent]=3010
    [cloudbrain-broker]=3015 [shadowd]=4190 [gideon]=3011
)
declare -A TOKENS=(
    [sentinel]=CAMELOT_SENTINEL_TOKEN [vfs-guardian]=CAMELOT_VFS_TOKEN
    [node-agent]=CAMELOT_NODE_AGENT_TOKEN [cloudbrain-broker]=CAMELOT_CLOUDBRAIN_TOKEN
    [shadowd]="CAMELOT_SHADOW_TOKEN CAMELOT_SENTINEL_TOKEN" [gideon]=CAMELOT_GIDEON_TOKEN
)
declare -A PUBLIC_KEYS=(
    [sentinel]="" [vfs-guardian]=CAMELOT_SENTINEL_PUBLIC_KEY
    [node-agent]="CAMELOT_SENTINEL_PUBLIC_KEY CAMELOT_VFS_PUBLIC_KEY"
    [cloudbrain-broker]=CAMELOT_SENTINEL_PUBLIC_KEY [shadowd]=""
    [gideon]="CAMELOT_RECEIPT_PUBLIC_KEY CAMELOT_VFS_PUBLIC_KEY"
)

in_progress=""

say() { printf '%s\n' "$*"; }
fail() { printf 'ERROR: %s\n' "$*" >&2; exit 1; }
as_root() { if ((EUID == 0)); then "$@"; else sudo "$@"; fi; }
unit_value() { systemctl show --property "$2" --value "$1.service"; }

# Value a service will get at its next start. As in systemd, files override the unit.
setting() {
    local service="$1" name="$2" file
    {
        unit_value "$service" Environment | tr ' ' '\n'
        while read -r file _; do
            [[ -z "$file" ]] || as_root cat "$file" 2>/dev/null || true
        done < <(unit_value "$service" EnvironmentFiles)
    } | sed -n "s/^[[:space:]\"]*$name=//p" | tail -n 1 |
        sed -e 's/[[:space:]]*$//' -e "s/^[\"']//" -e "s/[\"']\$//"
}

health_url() {
    local port=""
    [[ -z "${PORT_SETTING[$1]:-}" ]] || port="$(setting "$1" "${PORT_SETTING[$1]}")"
    printf 'http://127.0.0.1:%s/health' "${port:-${DEFAULT_PORT[$1]}}"
}

# HTTP status of the health page, or 000 when nothing answers.
health_code() {
    curl --silent --output /dev/null --max-time 5 --write-out '%{http_code}' "$1" || true
}

# Key a running service says it signs with. Empty when it does not say.
live_key() {
    curl --silent --max-time 5 "$1" | sed -n "s/.*\"$2\":\"\([0-9a-f]\{64\}\)\".*/\1/p" || true
}

expected_key() {
    local ledger
    case "$2" in
        CAMELOT_SENTINEL_PUBLIC_KEY) live_key "$(health_url sentinel)" publicKey ;;
        CAMELOT_VFS_PUBLIC_KEY) live_key "$(health_url vfs-guardian)" attestationSigner ;;
        CAMELOT_RECEIPT_PUBLIC_KEY)
            ledger="$(setting "$1" CAMELOT_RECEIPT_URL)"
            live_key "${ledger:-http://127.0.0.1:3001}/health" signerPublicKey
            ;;
    esac
}

# Why a service cannot be updated. Empty when it can.
skip_reason() {
    local package="${PACKAGE[$1]:-$1}"
    if [[ "$(unit_value "$1" LoadState)" != loaded ]]; then
        say "not installed on this computer"
    elif [[ "$(unit_value "$1" ActiveState)" == inactive ]]; then
        say "installed but stopped; start it first if you want it updated"
    elif [[ "$(basename "$(program_path "$1")")" != "$package" ]]; then
        say "its unit does not run a program named $package"
    fi
}

program_path() {
    local path
    path="$(unit_value "$1" ExecStart | sed -n 's/^{ path=\([^ ]*\) .*/\1/p')"
    readlink -f "$path" || true
}

# Prints one line per problem. Never prints a token.
setting_problems() {
    local service="$1" name value live
    for name in ${TOKENS[$service]}; do
        value="$(setting "$service" "$name")"
        if ((${#value} < 24)) || [[ "$value" == replace-with* ]]; then
            say "$name must be a random secret of at least 24 characters"
        fi
    done
    for name in ${PUBLIC_KEYS[$service]}; do
        value="$(setting "$service" "$name")"
        live="$(expected_key "$service" "$name")"
        if [[ ! "$value" =~ ^[0-9a-fA-F]{64}$ ]]; then
            say "$name must be 64 hex characters${live:+; the running service reports $live}"
        elif [[ -z "$live" ]]; then
            say "$name cannot be checked, because the service that owns it did not report its key"
        elif [[ "${value,,}" != "$live" ]]; then
            say "$name does not match the running service, which reports $live"
        fi
    done
}

# Fills `ready` with services to update. Returns 1 if any has a settings problem.
check_all() {
    local service reason problems status=0
    ready=()
    for service in "$@"; do
        reason="$(skip_reason "$service")"
        if [[ -n "$reason" ]]; then
            say "SKIP  $service: $reason"
            continue
        fi
        problems="$(setting_problems "$service")"
        if [[ -n "$problems" ]]; then
            say "FIX   $service:"
            say "$problems" | sed 's/^/        /'
            status=1
        else
            say "OK    $service"
            ready+=("$service")
        fi
    done
    return "$status"
}

build() {
    local service args=()
    command -v cargo >/dev/null || fail "cargo was not found; run this as the user who has Rust, without sudo"
    for service in "$@"; do args+=(--package "${PACKAGE[$service]:-$service}"); done
    say "Building from $(git -C "$REPO" log -1 --format='%h %s')"
    # Two jobs at low priority leave room for the services that are running.
    (cd "$REPO" && CARGO_TARGET_DIR="$REPO/target" CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}" \
        nice -n 19 cargo build --release "${args[@]}") 9<&-
}

# Two runs at once could overwrite the only good backup. Held until this script ends.
take_lock() {
    as_root touch "$LOCK_FILE"
    as_root chmod 0644 "$LOCK_FILE"
    exec 9< "$LOCK_FILE"
    flock --nonblock 9 || fail "another deploy or rollback is running; nothing was changed"
}

put_program() {
    as_root install -m 0755 "$1" "$2.new" && as_root mv -f "$2.new" "$2"
}

# A service that was not ready before only has to answer, because what it waits
# for may still be missing.
good_enough() { [[ "$1" == 200 || ("$2" != 200 && "$1" != 000) ]]; }

# Succeeds once the service answers, stays up and still answers.
wait_until_up() {
    local service="$1" before="$2" url code pid deadline=$((SECONDS + READY_SECONDS))
    url="$(health_url "$service")"
    while ((SECONDS < deadline)); do
        if good_enough "$(health_code "$url")" "$before"; then
            pid="$(unit_value "$service" MainPID)"
            sleep "$SETTLE_SECONDS"
            [[ "$pid" != 0 && "$(unit_value "$service" MainPID)" == "$pid" ]] || return 1
            code="$(health_code "$url")"
            good_enough "$code" "$before" || continue
            [[ "$code" == 200 ]] || say "NOTE  $service runs but reports not ready ($code), as before"
            return 0
        fi
        sleep 1
    done
    return 1
}

restore() {
    local saved="$BACKUP_DIR/$1"
    put_program "$saved" "$(program_path "$1")" || return 1
    as_root systemctl reset-failed "$1.service" || true
    as_root systemctl restart "$1.service"
}

# Runs on every exit, so Ctrl+C or a lost connection also undoes a half-done swap.
undo_in_progress() {
    local service="$in_progress"
    [[ -n "$service" ]] || return 0
    in_progress=""
    trap '' INT TERM HUP
    say "Putting the old $service back"
    if restore "$service" && wait_until_up "$service" 000; then
        say "The old $service is running again. Its log: journalctl -u $service -n 50"
    else
        say "The old $service did not come back either. See: journalctl -u $service -n 50" >&2
    fi
}

swap() {
    local service="$1" program built before
    program="$(program_path "$service")"
    built="$REPO/target/release/${PACKAGE[$service]:-$service}"
    if as_root cmp --silent "$built" "$program"; then
        say "SAME  $service already runs this version"
        return 0
    fi
    before="$(health_code "$(health_url "$service")")"
    as_root install -d -m 0700 "$BACKUP_DIR"
    as_root cp --preserve "$program" "$BACKUP_DIR/$service"
    in_progress="$service"
    put_program "$built" "$program"
    as_root systemctl restart "$service.service"
    wait_until_up "$service" "$before" || fail "the new $service did not start properly"
    in_progress=""
    say "DONE  $service"
}

deploy() {
    local service
    check_all "$@" || fail "nothing was changed; fix the settings above and run this again"
    ((${#ready[@]})) || fail "none of these services are running here, so there is nothing to update"
    build "${ready[@]}"
    for service in "${ready[@]}"; do swap "$service"; done
}

rollback() {
    local service
    for service in "$@"; do
        as_root test -f "$BACKUP_DIR/$service" || fail "there is no saved version of $service"
    done
    for service in "$@"; do
        restore "$service"
        wait_until_up "$service" 000 || fail "$service did not start; see journalctl -u $service -n 50"
        say "BACK  $service runs its saved version"
    done
}

usage() {
    say "Usage: $0 check|deploy|rollback [service ...]"
    say "  check     look only; change nothing"
    say "  deploy    build, then replace running services one at a time"
    say "  rollback  put back the version saved by the last deploy (name the services)"
    say "Services: ${SERVICES[*]}"
}

main() {
    local action="${1:-}" service
    [[ $# -eq 0 ]] || shift
    for service in "$@"; do
        [[ " ${SERVICES[*]} " == *" $service "* ]] || fail "unknown service: $service"
    done
    [[ "$action" =~ ^(check|deploy|rollback)$ ]] || { usage; exit 2; }
    as_root true || fail "this needs root rights, to read settings and restart services"
    [[ "$action" == check ]] || take_lock
    trap undo_in_progress EXIT
    case "$action" in
        check) check_all "${@:-${SERVICES[@]}}" ;;
        deploy) deploy "${@:-${SERVICES[@]}}" ;;
        rollback) (($#)) || fail "name the services to put back"; rollback "$@" ;;
    esac
}

main "$@"
