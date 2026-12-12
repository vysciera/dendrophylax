#!/bin/sh
# Off-site copy of everything Dendrophylax keeps: a fresh database backup, then
# restic of the data root and state (database backups included). The secret key
# (/etc/dendrophylax/secret.key) is deliberately left out: store it elsewhere.
#
#   RESTIC_REPOSITORY=s3:... RESTIC_PASSWORD_FILE=/etc/dendrophylax/restic.pass sudo -E deploy/backup-offsite.sh
set -eu
APPS_ROOT=${APPS_ROOT:-/srv/nvme/apps}
: "${RESTIC_REPOSITORY:?set RESTIC_REPOSITORY}"
[ -n "${RESTIC_PASSWORD:-}${RESTIC_PASSWORD_FILE:-}" ] || { echo "set RESTIC_PASSWORD or RESTIC_PASSWORD_FILE" >&2; exit 1; }
command -v restic >/dev/null || { echo "install restic: sudo apt install restic" >&2; exit 1; }

dendrophylax backup >/dev/null
restic snapshots >/dev/null 2>&1 || restic init
restic backup "$APPS_ROOT/dendrophylax" "$APPS_ROOT/_system" --tag dendrophylax
restic forget --prune --tag dendrophylax --keep-daily 7 --keep-weekly 4 --keep-monthly 6
restic check --read-data-subset=5%
echo "off-site backup complete"
