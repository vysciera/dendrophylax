#!/bin/sh
# Health check for a timer: Dendrophylax, Docker, Caddy, the management site,
# and a recent database backup. Posts to ALERT_WEBHOOK_URL (JSON {"text"}) on failure.
set -u
. /etc/dendrophylax/dendrophylax.env 2>/dev/null || true
BACKUP_DIR=${DENDROPHYLAX_BACKUP_DIR:-/srv/nvme/apps/_system/dendrophylax/backups}
HOST=${DENDROPHYLAX_MANAGEMENT_HOSTNAME:-apps.localhost}
problem=""
status=$(dendrophylax status 2>&1) || problem="dendrophylax is not answering: $status"
if [ -z "$problem" ] && ! printf '%s' "$status" | grep -q '"status": "ok"'; then
  problem="dendrophylax reports degraded: $(printf '%s' "$status" | tr -d '\n' | cut -c1-300)"
fi
if [ -z "$problem" ] && [ "$(docker inspect -f '{{.State.Running}}' dendrophylax-caddy 2>/dev/null)" != "true" ]; then
  problem="the Caddy container is not running"
fi
if [ -z "$problem" ] && [ "$(docker inspect -f '{{.State.Running}}' cypress 2>/dev/null)" != "true" ]; then
  problem="the Cypress container is not running"
fi
if [ -z "$problem" ] && ! curl -fsS --max-time 10 "https://$HOST/api/healthz" >/dev/null 2>&1; then
  problem="https://$HOST/api/healthz is not answering"
fi
if [ -z "$problem" ] && [ "${DENDROPHYLAX_BACKUP_INTERVAL:-24h}" != "0" ] \
  && ! find "$BACKUP_DIR" -mindepth 1 -maxdepth 1 -type d -name 'dendrophylax-*' -mtime -2 2>/dev/null | grep -q .; then
  problem="no database backup in the last 48 hours"
fi
[ -z "$problem" ] && { echo "healthy"; exit 0; }
echo "$problem" >&2
if [ -n "${ALERT_WEBHOOK_URL:-}" ]; then
  escaped=$(printf '%s' "$problem" | sed 's/\\/\\\\/g; s/"/\\"/g')
  curl -fsS --max-time 10 -H 'Content-Type: application/json' -d "{\"text\":\"$escaped\"}" "$ALERT_WEBHOOK_URL" >/dev/null || true
fi
exit 1
