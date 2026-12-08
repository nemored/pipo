#!/usr/bin/env bash
# One-time host setup. Run as root on the Debian 12 box:  sudo ./deploy/install.sh
# Creates an unprivileged `pipo` user, installs runtime libs and systemd units.
set -eu
[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }
SRC=$(cd "$(dirname "$0")" && pwd)

# PIPO_SKIP_APT=1 is for CI, where the runtime libs are irrelevant (fake binary).
[ -n "${PIPO_SKIP_APT:-}" ] || { apt-get update -qq && apt-get install -y --no-install-recommends curl ca-certificates sudo util-linux dbus libssl3 libsqlite3-0 ; }
# Unprivileged `systemctl show/is-active` (used by the deploy health check) talks to
# systemd over D-Bus; minimal Debian installs may not have it running.
systemctl start dbus.socket 2>/dev/null || true
id pipo >/dev/null 2>&1 || useradd --system --create-home --shell /bin/bash pipo
H=$(getent passwd pipo | cut -d: -f6)
install -d -o pipo -g pipo -m 0755 "$H/bin" "$H/releases"
install -d -o pipo -g pipo -m 0755 "$H/etc" "$H/state"
install -o pipo -g pipo -m 0755 "$SRC/pipo-deploy.sh" "$H/bin/"

# Per-host environment for pipo.service (read via EnvironmentFile=). Seeded once, never
# overwritten, so operators can edit it freely. Tracing is on by default; see docs/tracing.md.
if [ ! -e "$H/etc/pipo.env" ]; then
    printf '# Environment for pipo.service, one KEY=value per line (no quotes, no expansion).\n# Apply changes with: sudo systemctl restart pipo.service\nPIPO_TRACE_FILE=%s/state/trace.jsonl\n' "$H" >"$H/etc/pipo.env"
    chown pipo:pipo "$H/etc/pipo.env"; chmod 0600 "$H/etc/pipo.env"
fi

for u in pipo.service pipo-deploy.service pipo-deploy.timer; do
    sed "s#@HOME@#$H#g" "$SRC/$u" >"/etc/systemd/system/$u"
done

# Let the deploy user restart exactly one unit, nothing else.
echo "pipo ALL=(root) NOPASSWD: /usr/bin/systemctl restart pipo.service" >/etc/sudoers.d/pipo-deploy
chmod 0440 /etc/sudoers.d/pipo-deploy; visudo -cf /etc/sudoers.d/pipo-deploy >/dev/null

# Keep the journal small: disk is scarce.
install -d /etc/systemd/journald.conf.d
printf '[Journal]\nSystemMaxUse=200M\nMaxRetentionSec=2week\n' >/etc/systemd/journald.conf.d/pipo.conf
systemctl restart systemd-journald

systemctl daemon-reload
systemctl enable pipo.service
systemctl enable --now pipo-deploy.timer

cat <<MSG
Installed. Next: put your pipo config at $H/etc/config.json (owner pipo, chmod 600),
optionally copy an existing SQLite db to $H/state/pipo.sqlite3, then run the first deploy:
  sudo systemctl start pipo-deploy.service
Env:   $H/etc/pipo.env (per-host settings; tracing is enabled there)
Logs:  journalctl -fu pipo -u pipo-deploy
MSG
