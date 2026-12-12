#!/bin/sh
# One-command install of Dendrophylax + Caddy + Cypress on a fresh 64-bit
# Raspberry Pi OS Lite (or any arm64/amd64 Debian). Safe to run again: a rerun
# pulls both repositories, rebuilds, and restarts with the same settings.
#
#   curl -fsSL https://raw.githubusercontent.com/vysciera/dendrophylax/main/deploy/install-pi.sh \
#     | sudo DOMAIN=apps.example.com EMAIL=you@example.com sh
#
# DOMAIN        the management hostname Cypress is served at (required on first run)
# EMAIL         ACME account email for Let's Encrypt (recommended)
# APPS_ROOT     data root (default /srv/nvme/apps if /srv/nvme is mounted, else /srv/apps)
# SRC_ROOT      where the repositories are checked out (default /opt/neworigami)
# DENDROPHYLAX_REPO, CYPRESS_REPO, BRANCH   sources (default GitHub vysciera/*, main)
# CADDY_IMAGE   default caddy:2-alpine
# BUILD_JOBS    cargo jobs; defaults to 1 below 3 GB of RAM, 2 below 6 GB
set -eu

say() { printf '\033[1m==> %s\033[0m\n' "$*"; }
die() { printf 'install-pi: %s\n' "$*" >&2; exit 1; }

[ "$(id -u)" -eq 0 ] || die "run as root (sudo)"
case "$(uname -m)" in aarch64|arm64|x86_64) ;; *) die "needs a 64-bit OS (got $(uname -m)); use Raspberry Pi OS Lite 64-bit" ;; esac

ETC=/etc/dendrophylax
ENV_FILE=$ETC/dendrophylax.env
CYPRESS_ENV=$ETC/cypress.env
SRC_ROOT=${SRC_ROOT:-/opt/neworigami}
BRANCH=${BRANCH:-main}
DENDROPHYLAX_REPO=${DENDROPHYLAX_REPO:-https://github.com/vysciera/dendrophylax.git}
CYPRESS_REPO=${CYPRESS_REPO:-https://github.com/vysciera/cypress.git}
CADDY_IMAGE=${CADDY_IMAGE:-caddy:2-alpine}

# Earlier answers win on reruns unless given again.
current() { [ -f "$ENV_FILE" ] && sed -n "s/^DENDROPHYLAX_$1=//p" "$ENV_FILE" | tail -1 || true; }
DOMAIN=${DOMAIN:-$(current MANAGEMENT_HOSTNAME)}
[ -n "$DOMAIN" ] && [ "$DOMAIN" != apps.localhost ] || die "set DOMAIN=<management hostname>, e.g. DOMAIN=apps.example.com"
printf '%s' "$DOMAIN" | grep -Eq '^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$' || die "DOMAIN must be a lowercase hostname"
if [ -z "${APPS_ROOT:-}" ]; then
  APPS_ROOT=$(current STATE_DIR | sed 's#/_system/dendrophylax$##')
  if [ -z "$APPS_ROOT" ]; then
    if mountpoint -q /srv/nvme 2>/dev/null; then APPS_ROOT=/srv/nvme/apps; else APPS_ROOT=/srv/apps; fi
  fi
fi
EMAIL=${EMAIL:-$( [ -f "$APPS_ROOT/_system/caddy/Caddyfile" ] && sed -n 's/^[[:space:]]*email[[:space:]]*//p' "$APPS_ROOT/_system/caddy/Caddyfile" | head -1 || true)}

say "management site https://$DOMAIN, data in $APPS_ROOT"

# --- packages and Docker -----------------------------------------------------
say "installing packages"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq ca-certificates curl git >/dev/null
docker_ok() {
  command -v docker >/dev/null 2>&1 || return 1
  api=$(docker version --format '{{.Server.APIVersion}}' 2>/dev/null) || return 1
  [ "$(printf '%s\n1.44\n' "$api" | sort -V | head -1)" = 1.44 ]
}
if ! docker_ok; then
  say "installing Docker CE (Dendrophylax needs Engine API 1.44+, Docker 25+)"
  if dpkg -s docker.io >/dev/null 2>&1; then apt-get remove -y -qq docker.io >/dev/null || true; fi
  curl -fsSL https://get.docker.com | sh >/dev/null
  systemctl enable --now docker >/dev/null
  docker_ok || die "Docker is installed but its API is older than 1.44"
fi

# Memory limits need the memory cgroup, which Raspberry Pi kernels leave off.
REBOOT=""
if [ -f /sys/fs/cgroup/cgroup.controllers ] && ! grep -qw memory /sys/fs/cgroup/cgroup.controllers; then
  for cmdline in /boot/firmware/cmdline.txt /boot/cmdline.txt; do
    [ -f "$cmdline" ] || continue
    if ! grep -q 'cgroup_enable=memory' "$cmdline"; then
      cp "$cmdline" "$cmdline.before-dendrophylax"
      sed -i '1 s/$/ cgroup_enable=memory cgroup_memory=1/' "$cmdline"
      REBOOT="enabled the memory cgroup in $cmdline (backup alongside); reboot for container memory limits to apply"
    fi
    break
  done
fi

# --- sources -----------------------------------------------------------------
checkout() { # url dir
  if [ -d "$2/.git" ]; then
    git -C "$2" fetch -q --depth 1 origin "$BRANCH"
    git -C "$2" reset -q --hard FETCH_HEAD
  else
    git clone -q --depth 1 --branch "$BRANCH" "$1" "$2"
  fi
}
say "fetching sources into $SRC_ROOT"
install -d -m 0755 "$SRC_ROOT"
checkout "$DENDROPHYLAX_REPO" "$SRC_ROOT/dendrophylax"
checkout "$CYPRESS_REPO" "$SRC_ROOT/cypress"
D_SRC=$SRC_ROOT/dendrophylax
C_SRC=$SRC_ROOT/cypress

# --- build -------------------------------------------------------------------
MEM_KB=$(sed -n 's/^MemTotal:[[:space:]]*\([0-9]*\).*/\1/p' /proc/meminfo)
SWAP_KB=$(sed -n 's/^SwapTotal:[[:space:]]*\([0-9]*\).*/\1/p' /proc/meminfo)
if [ -z "${BUILD_JOBS:-}" ]; then
  if [ "$MEM_KB" -lt 3000000 ]; then BUILD_JOBS=1; elif [ "$MEM_KB" -lt 6000000 ]; then BUILD_JOBS=2; else BUILD_JOBS=""; fi
fi
TEMP_SWAP=""
cleanup_swap() {
  if [ -n "$TEMP_SWAP" ]; then swapoff "$TEMP_SWAP" 2>/dev/null || true; rm -f "$TEMP_SWAP"; fi
}
trap cleanup_swap EXIT
if [ $((MEM_KB + SWAP_KB)) -lt 6000000 ]; then
  TEMP_SWAP=/var/tmp/dendrophylax-build.swap
  say "adding 3 GB of temporary swap for the Rust build"
  fallocate -l 3G "$TEMP_SWAP" 2>/dev/null || dd if=/dev/zero of="$TEMP_SWAP" bs=1M count=3072 status=none
  chmod 600 "$TEMP_SWAP" && mkswap -q "$TEMP_SWAP" >/dev/null && swapon "$TEMP_SWAP"
fi

say "building dendrophylax (Rust, inside Docker; 10-40 minutes on a Pi the first time)"
DOCKER_BUILDKIT=1 docker build ${BUILD_JOBS:+--build-arg CARGO_BUILD_JOBS=$BUILD_JOBS} \
  -f "$D_SRC/Dockerfile.static" -t dendrophylax-static:local "$D_SRC"
tmp=$(docker create dendrophylax-static:local)
docker cp "$tmp:/usr/local/bin/dendrophylax" /usr/local/bin/dendrophylax.new >/dev/null
docker rm "$tmp" >/dev/null
chmod 0755 /usr/local/bin/dendrophylax.new
/usr/local/bin/dendrophylax.new version >/dev/null || die "the built binary does not run on this host"

say "building cypress (Go)"
C_VERSION=$(git -C "$C_SRC" rev-parse --short HEAD)
DOCKER_BUILDKIT=1 docker build -q --build-arg VERSION="$C_VERSION" -t cypress:local "$C_SRC" >/dev/null
cleanup_swap; TEMP_SWAP=""

# --- layout and configuration ------------------------------------------------
say "writing configuration"
install -d -m 0700 "$APPS_ROOT/dendrophylax" "$APPS_ROOT/_system/dendrophylax"
install -d -m 0755 "$APPS_ROOT/_system" "$APPS_ROOT/_system/caddy" "$APPS_ROOT/_system/caddy/sites"
install -d -m 0700 -o 65532 -g 65532 "$APPS_ROOT/_system/cypress"
install -d -m 0755 "$ETC" /run/dendrophylax /run/dendrophylax/caddy
getent group dendrophylax >/dev/null || groupadd --system dendrophylax
SOCKET_GID=$(getent group dendrophylax | cut -d: -f3)

[ -f "$ENV_FILE" ] || install -m 0600 "$D_SRC/deploy/dendrophylax.env.example" "$ENV_FILE"
set_env() { # KEY VALUE
  if grep -q "^DENDROPHYLAX_$1=" "$ENV_FILE"; then
    sed -i "s|^DENDROPHYLAX_$1=.*|DENDROPHYLAX_$1=$2|" "$ENV_FILE"
  else
    printf 'DENDROPHYLAX_%s=%s\n' "$1" "$2" >> "$ENV_FILE"
  fi
}
set_env MANAGEMENT_HOSTNAME "$DOMAIN"
set_env MANAGEMENT_UPSTREAM cypress:8080
set_env SOCKET_GID "$SOCKET_GID"
set_env STATE_DIR "$APPS_ROOT/_system/dendrophylax"
set_env DATA_ROOT "$APPS_ROOT/dendrophylax"
set_env DOCKER_DATA_ROOT "$APPS_ROOT/dendrophylax"
set_env CADDY_ROOT "$APPS_ROOT/_system/caddy"
set_env BACKUP_DIR "$APPS_ROOT/_system/dendrophylax/backups"
set_env SECRET_KEY_FILE "$ETC/secret.key"
chmod 0600 "$ENV_FILE"
[ -f "$ETC/ghcr_token" ] || install -m 0600 /dev/null "$ETC/ghcr_token"
NEW_KEY=""
if [ ! -f "$ETC/secret.key" ]; then
  (umask 077; od -An -N32 -tx1 /dev/urandom | tr -d ' \n' > "$ETC/secret.key")
  NEW_KEY=1
fi

{
  printf '{\n\tadmin unix//run/caddy-admin/admin.sock|0660\n'
  [ -n "$EMAIL" ] && printf '\temail %s\n' "$EMAIL"
  printf '}\n\nimport /etc/caddy/sites/*.caddy\n'
} > "$APPS_ROOT/_system/caddy/Caddyfile"
[ -f "$APPS_ROOT/_system/caddy/sites/dendrophylax-managed.caddy" ] \
  || echo "# generated by dendrophylax; do not edit" > "$APPS_ROOT/_system/caddy/sites/dendrophylax-managed.caddy"

if [ ! -f "$CYPRESS_ENV" ]; then
  (umask 077; printf 'CYPRESS_SETUP_TOKEN=%s\n' "$(od -An -N24 -tx1 /dev/urandom | tr -d ' \n')" > "$CYPRESS_ENV")
fi
SETUP_TOKEN=$(sed -n 's/^CYPRESS_SETUP_TOKEN=//p' "$CYPRESS_ENV")

# --- containers and services -------------------------------------------------
docker network inspect dendrophylax-proxy >/dev/null 2>&1 || docker network create dendrophylax-proxy >/dev/null

say "starting Caddy"
# Registries have bad minutes (502s, timeouts): retry, and fall back to a copy already here.
pulled=""
for wait in 0 5 15 30 60; do
  sleep "$wait"
  if docker pull -q "$CADDY_IMAGE" >/dev/null; then pulled=1; break; fi
  echo "pulling $CADDY_IMAGE failed; retrying" >&2
done
if [ -z "$pulled" ]; then
  docker image inspect "$CADDY_IMAGE" >/dev/null 2>&1 || die "could not pull $CADDY_IMAGE; check the Pi's network and rerun"
  echo "using the copy of $CADDY_IMAGE already on this Pi" >&2
fi
docker rm -f dendrophylax-caddy >/dev/null 2>&1 || true
docker run -d --name dendrophylax-caddy --restart unless-stopped \
  --network dendrophylax-proxy \
  -p 80:80 -p 443:443 -p 443:443/udp \
  -v "$APPS_ROOT/_system/caddy:/etc/caddy:ro" \
  -v /run/dendrophylax/caddy:/run/caddy-admin \
  -v dendrophylax-caddy-data:/data -v dendrophylax-caddy-config:/config \
  --cap-drop ALL --cap-add NET_BIND_SERVICE --security-opt no-new-privileges:true \
  "$CADDY_IMAGE" caddy run --config /etc/caddy/Caddyfile --adapter caddyfile >/dev/null

say "starting Dendrophylax"
systemctl stop dendrophylax 2>/dev/null || true
mv -f /usr/local/bin/dendrophylax.new /usr/local/bin/dendrophylax
if [ "$APPS_ROOT" = /srv/nvme/apps ]; then MOUNT=/srv/nvme; else MOUNT=$(dirname "$APPS_ROOT"); fi
sed -e "s|/srv/nvme/apps|$APPS_ROOT|g" -e "s|RequiresMountsFor=/srv/nvme|RequiresMountsFor=$MOUNT|" \
  "$D_SRC/deploy/dendrophylax.service" > /etc/systemd/system/dendrophylax.service
install -d -m 0755 /usr/local/lib/dendrophylax
install -m 0755 "$D_SRC/deploy/check-health.sh" /usr/local/lib/dendrophylax/check-health.sh
install -m 0755 "$D_SRC/deploy/backup-offsite.sh" /usr/local/lib/dendrophylax/backup-offsite.sh
install -m 0644 "$D_SRC/deploy/dendrophylax-health.service" "$D_SRC/deploy/dendrophylax-health.timer" /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now dendrophylax >/dev/null
systemctl restart dendrophylax
i=0
until dendrophylax status >/dev/null 2>&1; do
  i=$((i + 1)); [ "$i" -lt 60 ] || die "dendrophylax did not come up; see: journalctl -u dendrophylax -n 50"
  sleep 1
done

say "starting Cypress"
docker rm -f cypress >/dev/null 2>&1 || true
docker run -d --name cypress --restart unless-stopped \
  --network dendrophylax-proxy \
  --group-add "$SOCKET_GID" \
  -v /run/dendrophylax:/run/dendrophylax:ro \
  -v "$APPS_ROOT/_system/cypress:/data" \
  --env-file "$CYPRESS_ENV" \
  --read-only --tmpfs /tmp --cap-drop ALL --security-opt no-new-privileges:true \
  --memory 256m --pids-limit 128 \
  cypress:local >/dev/null
systemctl enable --now dendrophylax-health.timer >/dev/null

# --- done --------------------------------------------------------------------
IP=$(hostname -I 2>/dev/null | awk '{print $1}')
PUBLIC=$(curl -fsS --max-time 5 https://api.ipify.org 2>/dev/null || true)
cat <<DONE

Installed. Dendrophylax $(dendrophylax version 2>/dev/null | awk '{print $2}'), Cypress $C_VERSION.

  1. DNS: point an A record for $DOMAIN at your public IP${PUBLIC:+ ($PUBLIC)}.
  2. Router: forward TCP 80 and 443 (and UDP 443) to this Pi${IP:+ ($IP)}.
  3. Open https://$DOMAIN and register the owner with this setup token:

       $SETUP_TOKEN

     (also in $CYPRESS_ENV; it stops working once the owner exists)

  Status:  sudo dendrophylax status
  Logs:    journalctl -u dendrophylax -f   ·   docker logs -f cypress   ·   docker logs -f dendrophylax-caddy
  Update:  rerun this script.
DONE
[ -n "$NEW_KEY" ] && printf '\n  Back up %s somewhere off this Pi: without it, stored secrets cannot be decrypted.\n' "$ETC/secret.key"
[ -n "$REBOOT" ] && printf '\n  Note: %s.\n' "$REBOOT"
exit 0
