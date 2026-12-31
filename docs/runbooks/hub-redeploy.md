# Redeploy hub services

`infra/scripts/redeploy-hub.sh` updates `sentinel`, `vfs-guardian`, `node-agent`,
`cloudbrain-broker`, `shadowd` and `gideon`. Run it on the hub, as the user who has
Rust installed. It uses `sudo` when it needs root.

```bash
git switch main && git pull
infra/scripts/redeploy-hub.sh check    # looks only, changes nothing
infra/scripts/redeploy-hub.sh deploy
```

To work on some services only, add their names: `deploy sentinel gideon`.

## What deploy does

1. Checks every service first. If any setting is wrong, nothing is changed.
2. Builds the new programs while the old ones keep running.
3. Replaces one service at a time. If the new one does not start, or you press
   Ctrl+C, the old one is put back and the run stops. Services already updated keep
   the new version.

To undo a finished deploy: `infra/scripts/redeploy-hub.sh rollback gideon`. This goes
back one version. It restores the program only, not data or settings.

## What check prints

| Line | Meaning |
| --- | --- |
| `OK` | Ready to update |
| `FIX` | Settings to correct in the service's file in `/etc/camelot/` |
| `SKIP` | Not installed, stopped, or running something else. Never touched |

Public keys are compared with what the running services report. Tokens are never
printed. Make one with `openssl rand -hex 24`.

If `check` cannot confirm `CAMELOT_RECEIPT_PUBLIC_KEY`, look at port 3001. The receipt
ledger uses it by default, and so does the Node Bifrost gateway (`camelot-bifrost`).
Only one of them can have it. If the ledger moves, set `CAMELOT_RECEIPT_URL` for Gideon.

## First install

This script does not install a service that is not there yet. That also needs its unit
file, its user, its settings and the services it depends on.
