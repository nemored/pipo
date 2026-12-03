#!/usr/bin/env bash
# Minimal supervisor for pipo (no systemd, no containers).
# Runs $PIPO_HOME/current/pipo, restarts it with backoff when it exits, and
# holds a lock so only one supervisor ever runs. Safe to launch repeatedly.
#
# To restart pipo onto a new release: `kill -TERM $(cat $PIPO_HOME/state/pipo.pid)`
# To stop everything:                 `kill -TERM $(cat $PIPO_HOME/state/supervisor.pid)`
set -u

PIPO_HOME=${PIPO_HOME:-$HOME}
STATE=$PIPO_HOME/state
LOG=$PIPO_HOME/log/pipo.log
CONFIG=${CONFIG_PATH:-$PIPO_HOME/etc/config.json}
DB=${DB_PATH:-$STATE/pipo.sqlite3}
MIN_HEALTHY=60   # seconds a run must last to count as healthy

mkdir -p "$STATE" "$(dirname "$LOG")"

exec 9>"$STATE/supervisor.lock"
flock -n 9 || exit 0          # another supervisor already owns the lock
echo $$ >"$STATE/supervisor.pid"

child=0
stop=0
on_term() { stop=1; [ "$child" -gt 0 ] && kill -TERM "$child" 2>/dev/null; }
trap on_term TERM INT

backoff=1
echo 0 >"$STATE/crashes"
while [ "$stop" -eq 0 ]; do
    start=$(date +%s)
    echo "[$(date -u +%FT%TZ)] supervisor: starting $(readlink "$PIPO_HOME/current")" >>"$LOG"
    # fd 9 is closed for the child so a lingering pipo cannot hold the lock.
    "$PIPO_HOME/current/pipo" "$CONFIG" "$DB" >>"$LOG" 2>&1 9>&- &
    child=$!
    echo $child >"$STATE/pipo.pid"
    wait "$child"; rc=$?
    # `wait` returns early when a trapped signal arrives; reap the real exit.
    [ "$stop" -eq 1 ] && { wait "$child" 2>/dev/null; break; }
    child=0
    ran=$(( $(date +%s) - start ))
    echo "[$(date -u +%FT%TZ)] supervisor: pipo exited rc=$rc after ${ran}s" >>"$LOG"
    if [ "$ran" -ge "$MIN_HEALTHY" ]; then
        backoff=1; echo 0 >"$STATE/crashes"
    else
        # rc 143 = our own SIGTERM from a deploy restart; not a crash.
        [ "$rc" -eq 143 ] || echo $(( $(cat "$STATE/crashes" 2>/dev/null || echo 0) + 1 )) >"$STATE/crashes"
        sleep "$backoff" & wait $!
        backoff=$(( backoff * 2 > 60 ? 60 : backoff * 2 ))
    fi
done
rm -f "$STATE/pipo.pid" "$STATE/supervisor.pid"
