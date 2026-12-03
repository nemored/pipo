#!/usr/bin/env bash
# One-time host setup. Run as root on the Debian 12 box:  sudo ./deploy/install.sh
# Creates an unprivileged `pipo` user, installs runtime libs + cron entries.
set -eu
[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }
SRC=$(cd "$(dirname "$0")" && pwd)

apt-get install -y --no-install-recommends curl ca-certificates cron util-linux libssl3 libsqlite3-0
id pipo >/dev/null 2>&1 || useradd --system --create-home --shell /bin/bash pipo
H=$(getent passwd pipo | cut -d: -f6)
install -d -o pipo -g pipo -m 0755 "$H/bin" "$H/etc" "$H/state" "$H/log" "$H/releases"
install -o pipo -g pipo -m 0755 "$SRC/pipo-deploy.sh" "$SRC/pipo-supervisor.sh" "$H/bin/"

# Cron: check for a release every 5 min (also revives the supervisor); start at boot.
( crontab -u pipo -l 2>/dev/null | grep -v pipo-deploy.sh || true
  echo "@reboot     PIPO_HOME=$H $H/bin/pipo-deploy.sh"
  echo "*/5 * * * * PIPO_HOME=$H nice -n 10 $H/bin/pipo-deploy.sh"
) | crontab -u pipo -
systemctl enable --now cron 2>/dev/null || service cron start 2>/dev/null || true

cat <<MSG
Installed under $H.
Next: put your pipo config at $H/etc/config.json (chmod 600), optionally copy an
existing SQLite db to $H/state/pipo.sqlite3, then trigger the first deploy:
  sudo -u pipo PIPO_HOME=$H $H/bin/pipo-deploy.sh
MSG
