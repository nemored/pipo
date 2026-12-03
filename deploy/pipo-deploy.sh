#!/usr/bin/env bash
# Pull-based continuous deployment for pipo. Run from cron every few minutes.
#
#  1. Fetch the tiny .sha256 file of the rolling "deploy" GitHub release.
#  2. If it differs from what is installed, download + verify the tarball.
#  3. Unpack to releases/<git-sha>, flip the `current` symlink, restart pipo.
#  4. If the new build crash-loops, flip back and remember it as rejected.
#  5. Prune old releases and cap the log size (disk is scarce).
#  6. Make sure the supervisor is running.
#
# Nothing is ever compiled on this host: CI builds on debian:12 and publishes.
set -eu

PIPO_HOME=${PIPO_HOME:-$HOME}
BASE_URL=${PIPO_BASE_URL:-https://github.com/nemored/pipo/releases/download/deploy}
ASSET=pipo-debian12-x86_64.tar.gz
KEEP=${PIPO_KEEP_RELEASES:-2}
LOG_MAX=$((10 * 1024 * 1024))
STATE=$PIPO_HOME/state REL=$PIPO_HOME/releases LOG=$PIPO_HOME/log/pipo.log
HERE=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$STATE" "$REL" "$(dirname "$LOG")"

exec 8>"$STATE/deploy.lock"
flock -n 8 || exit 0
say() { echo "[$(date -u +%FT%TZ)] deploy: $*" >>"$LOG"; }

ensure_supervisor() {
    if ! flock -n "$STATE/supervisor.lock" true 2>/dev/null; then return; fi
    [ -L "$PIPO_HOME/current" ] || return 0
    PIPO_HOME=$PIPO_HOME setsid nohup "$HERE/pipo-supervisor.sh" >/dev/null 2>&1 8>&- </dev/null &
}

restart_pipo() {
    local pid; pid=$(cat "$STATE/pipo.pid" 2>/dev/null || true)
    [ -n "$pid" ] && kill -TERM "$pid" 2>/dev/null || true
}

trim_log() {
    [ -f "$LOG" ] || return 0
    if [ "$(stat -c %s "$LOG")" -gt "$LOG_MAX" ]; then
        # Supervisor appends (O_APPEND), so copy-then-truncate is safe.
        tail -c $((LOG_MAX / 2)) "$LOG" >"$LOG.1" && : >"$LOG"
    fi
}

# ---- check for a new release ------------------------------------------------
want=$(nice -n 10 curl -fsSL --max-time 30 "$BASE_URL/$ASSET.sha256" | awk '{print $1}') || {
    say "could not reach release feed; skipping"; trim_log; ensure_supervisor; exit 0; }
have=$(cat "$STATE/installed.sha256" 2>/dev/null || true)
if [ -z "$want" ] || [ "$want" = "$have" ] || grep -qx "$want" "$STATE/rejected" 2>/dev/null; then
    trim_log; ensure_supervisor; exit 0
fi

# ---- download, verify, unpack ----------------------------------------------
tmp=$(mktemp -d "$PIPO_HOME/.dl.XXXXXX"); trap 'rm -rf "$tmp"' EXIT
say "new build $want; downloading"
nice -n 10 curl -fsSL --max-time 300 -o "$tmp/$ASSET" "$BASE_URL/$ASSET"
[ "$(sha256sum "$tmp/$ASSET" | awk '{print $1}')" = "$want" ] || { say "checksum mismatch; aborting"; exit 1; }
tar -xzf "$tmp/$ASSET" -C "$tmp"
gitsha=$(cat "$tmp/pipo/VERSION")
[ -x "$tmp/pipo/pipo" ] || { say "tarball has no pipo binary; aborting"; exit 1; }
rm -rf "${REL:?}/$gitsha"; mv "$tmp/pipo" "$REL/$gitsha"

# ---- switch + health check + rollback --------------------------------------
prev=$(readlink "$PIPO_HOME/current" 2>/dev/null || true)
ln -sfn "$REL/$gitsha" "$PIPO_HOME/current.new" && mv -T "$PIPO_HOME/current.new" "$PIPO_HOME/current"
echo 0 >"$STATE/crashes"
say "switched to $gitsha (was ${prev:-none})"
ensure_supervisor; restart_pipo
sleep "${PIPO_HEALTH_WAIT:-30}"
if [ "$(cat "$STATE/crashes" 2>/dev/null || echo 0)" -ge 2 ] && [ -n "$prev" ]; then
    say "$gitsha is crash-looping; rolling back to $prev"
    ln -sfn "$prev" "$PIPO_HOME/current.new" && mv -T "$PIPO_HOME/current.new" "$PIPO_HOME/current"
    echo "$want" >>"$STATE/rejected"
    restart_pipo
else
    echo "$want" >"$STATE/installed.sha256"
    say "$gitsha healthy"
fi

# ---- prune ------------------------------------------------------------------
cur=$(readlink "$PIPO_HOME/current")
ls -1dt "$REL"/*/ 2>/dev/null | sed 's:/$::' | tail -n +$((KEEP + 1)) | while read -r d; do
    [ "$d" = "$cur" ] || rm -rf "$d"
done
trim_log
