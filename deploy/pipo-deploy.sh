#!/usr/bin/env bash
# Pull-based continuous deployment for pipo, run by pipo-deploy.timer.
#
#  1. Fetch the tiny .sha256 file of the rolling "deploy" GitHub release.
#  2. If it differs from what is installed, download + verify the tarball.
#  3. Unpack to releases/<git-sha>, flip the `current` symlink, restart pipo.service.
#  4. If the new build is not stable afterwards, flip back and remember it as rejected.
#  5. Prune old releases (disk is scarce).
#
# Nothing is ever compiled on this host: CI builds on debian:12 and publishes.
# Output goes to the journal:  journalctl -u pipo-deploy
set -eu

PIPO_HOME=${PIPO_HOME:-$HOME}
BASE_URL=${PIPO_BASE_URL:-https://github.com/nemored/pipo/releases/download/deploy}
ASSET=pipo-debian12-x86_64.tar.gz
KEEP=${PIPO_KEEP_RELEASES:-2}
STATE=$PIPO_HOME/state REL=$PIPO_HOME/releases
mkdir -p "$STATE" "$REL"

exec 8>"$STATE/deploy.lock"
flock -n 8 || exit 0
say() { echo "deploy: $*"; }

restart_pipo() { sudo -n /usr/bin/systemctl restart pipo.service; }
restarts() { systemctl show -p NRestarts --value pipo.service; }
switch_to() { ln -sfn "$1" "$PIPO_HOME/current.new" && mv -T "$PIPO_HOME/current.new" "$PIPO_HOME/current"; }

# ---- check for a new release ------------------------------------------------
want=$(curl -fsSL --max-time 30 "$BASE_URL/$ASSET.sha256" | awk '{print $1}') || {
    say "could not reach release feed; skipping"; exit 0; }
have=$(cat "$STATE/installed.sha256" 2>/dev/null || true)
if [ -z "$want" ] || [ "$want" = "$have" ] || grep -qx "$want" "$STATE/rejected" 2>/dev/null; then
    exit 0
fi

# ---- download, verify, unpack ----------------------------------------------
tmp=$(mktemp -d "$PIPO_HOME/.dl.XXXXXX"); trap 'rm -rf "$tmp"' EXIT
say "new build $want; downloading"
curl -fsSL --max-time 300 -o "$tmp/$ASSET" "$BASE_URL/$ASSET"
[ "$(sha256sum "$tmp/$ASSET" | awk '{print $1}')" = "$want" ] || { say "checksum mismatch; aborting"; exit 1; }
tar -xzf "$tmp/$ASSET" -C "$tmp"
[ -x "$tmp/pipo/pipo" ] || { say "tarball has no pipo binary; aborting"; exit 1; }
gitsha=$(cat "$tmp/pipo/VERSION")
rm -rf "${REL:?}/$gitsha"; mv "$tmp/pipo" "$REL/$gitsha"

# ---- switch + health check + rollback --------------------------------------
prev=$(readlink "$PIPO_HOME/current" 2>/dev/null || true)
switch_to "$REL/$gitsha"
say "switched to $gitsha (was ${prev:-none})"
restart_pipo
n0=$(restarts)
sleep "${PIPO_HEALTH_WAIT:-30}"
if [ "$(systemctl is-active pipo.service)" = active ] && [ "$(restarts)" = "$n0" ]; then
    echo "$want" >"$STATE/installed.sha256"
    say "$gitsha healthy"
elif [ -n "$prev" ]; then
    say "$gitsha is unstable; rolling back to $prev"
    switch_to "$prev"
    echo "$want" >>"$STATE/rejected"
    restart_pipo
else
    say "$gitsha is unstable and there is nothing to roll back to"
fi

# ---- prune ------------------------------------------------------------------
cur=$(readlink "$PIPO_HOME/current")
ls -1dt "$REL"/*/ 2>/dev/null | sed 's:/$::' | tail -n +$((KEEP + 1)) | while read -r d; do
    [ "$d" = "$cur" ] || rm -rf "$d"
done
