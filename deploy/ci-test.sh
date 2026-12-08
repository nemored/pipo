#!/usr/bin/env bash
# Integration test of the deploy machinery against a REAL systemd.
# Needs root and a systemd-booted host (GitHub's ubuntu-latest runners qualify).
# Uses fake "pipo" builds served from a local file:// feed; no network, no Rust.
#
#   sudo ./deploy/ci-test.sh
set -euo pipefail
[ "$(id -u)" -eq 0 ] || { echo "run as root" >&2; exit 1; }
[ -d /run/systemd/system ] || { echo "systemd is not PID 1 here" >&2; exit 1; }
SRC=$(cd "$(dirname "$0")" && pwd)
FEED=/srv/pipo-feed
ASSET=pipo-debian12-x86_64.tar.gz

pass=0
trap 'rc=$?; [ $rc -ne 0 ] && { echo "::group::journal"; journalctl -u pipo -u pipo-deploy --no-pager | tail -100; echo "::endgroup::"; }; exit $rc' EXIT
ok()   { pass=$((pass + 1)); echo "ok   - $*"; }
fail() { echo "FAIL - $*" >&2; exit 1; }
check() { local d=$1; shift; if "$@"; then ok "$d"; else fail "$d"; fi; }

# ---- install the real units -------------------------------------------------
# Default to skipping apt (fake binary needs no libs); CI passes PIPO_SKIP_APT= to
# exercise the real package install on Debian 12.
export PIPO_SKIP_APT="${PIPO_SKIP_APT-1}"
echo "host: $(. /etc/os-release; echo "$PRETTY_NAME"), $(systemctl --version | head -1)"
"$SRC/install.sh" >/dev/null
H=$(getent passwd pipo | cut -d: -f6)
systemctl stop pipo-deploy.timer   # we drive deploys by hand; avoid racing the timer
install -d -m 0755 "$FEED"
install -d /etc/systemd/system/pipo-deploy.service.d
printf '[Service]\nEnvironment=PIPO_BASE_URL=file://%s\nEnvironment=PIPO_HEALTH_WAIT=5\n' "$FEED" \
    >/etc/systemd/system/pipo-deploy.service.d/ci.conf
systemctl daemon-reload

# Before the first deploy there is no binary yet, so verify's "not executable: No
# such file" for pipo.service is expected (ConditionPathExists covers it). Anything
# else it prints is a real problem.
verify_out=$(systemd-analyze verify /etc/systemd/system/pipo.service /etc/systemd/system/pipo-deploy.service \
    /etc/systemd/system/pipo-deploy.timer 2>&1 || true)
verify_rest=$(printf '%s\n' "$verify_out" | grep -v 'is not executable: No such file or directory' || true)
[ -z "$verify_rest" ] || echo "$verify_rest" >&2
check "units pass systemd-analyze verify (ignoring the pre-deploy missing binary)" test -z "$verify_rest"
check "pipo.service enabled" systemctl is-enabled --quiet pipo.service
systemctl start pipo.service || true   # skipped (not failed) while ConditionPathExists is unmet
check "pipo.service does not run before any release exists" \
    test "$(systemctl is-active pipo.service)" != active
check "MemoryMax is 1700M" test "$(systemctl show -p MemoryMax --value pipo.service)" = 1782579200
check "pipo user may NOT restart other units via sudo" \
    bash -c '! sudo -u pipo sudo -n /usr/bin/systemctl restart cron.service 2>/dev/null'

# ---- fake release builder ---------------------------------------------------
# $1=version label, $2=behaviour: good | crash
publish() {
    local w; w=$(mktemp -d); mkdir "$w/pipo"; echo "$1" >"$w/pipo/VERSION"
    if [ "$2" = good ]; then
        cat >"$w/pipo/pipo" <<BIN
#!/bin/sh
readlink -f "\$0" > $H/state/last_start
touch $H/state/can_write_state
printf '%s' "\${PIPO_TRACE_FILE:-unset}" > $H/state/env_seen
# ProtectHome=read-only must stop writes outside ReadWritePaths:
if touch $H/etc/should_fail 2>/dev/null; then touch $H/state/ro_broken; fi
exec sleep infinity
BIN
    else
        printf '#!/bin/sh\necho "fake crash"; exit 1\n' >"$w/pipo/pipo"
    fi
    chmod +x "$w/pipo/pipo"
    tar -czC "$w" -f "$FEED/$ASSET" pipo
    (cd "$FEED" && sha256sum "$ASSET" >"$ASSET.sha256"); chmod -R a+rX "$FEED"; rm -rf "$w"
}
deploy()  { systemctl start pipo-deploy.service; }   # oneshot: blocks until done
running() { basename "$(dirname "$(cat "$H/state/last_start")")"; }   # releases/<ver>/pipo -> <ver>
cur()     { basename "$(readlink "$H/current")"; }

# ---- 1. first deploy --------------------------------------------------------
publish v1 good; deploy
check "first deploy: current -> v1"           test "$(cur)" = v1
check "first deploy: pipo.service is active"  systemctl is-active --quiet pipo.service
check "first deploy: v1 is what is running"   test "$(running)" = v1
check "sandbox: state dir is writable"        test -e "$H/state/can_write_state"
check "sandbox: rest of home is read-only"    test ! -e "$H/state/ro_broken"
check "installed checksum recorded"           test -s "$H/state/installed.sha256"
check "env file: seeded by install.sh, owned by pipo" \
    test "$(stat -c %U:%a "$H/etc/pipo.env")" = pipo:600
check "env file: PIPO_TRACE_FILE reaches the process" \
    test "$(cat "$H/state/env_seen")" = "$H/state/trace.jsonl"
# An operator edit survives and takes effect on restart (as the unprivileged user).
printf 'PIPO_TRACE_FILE=/custom/trace.jsonl\n' >"$H/etc/pipo.env"
sudo -u pipo sudo -n /usr/bin/systemctl restart pipo.service; sleep 1
check "env file: an edit applies after restart" \
    test "$(cat "$H/state/env_seen")" = /custom/trace.jsonl

# ---- 2. no-op when nothing changed -----------------------------------------
t0=$(systemctl show -p ActiveEnterTimestampMonotonic --value pipo.service)
deploy
check "unchanged feed: pipo not restarted" \
    test "$(systemctl show -p ActiveEnterTimestampMonotonic --value pipo.service)" = "$t0"

# ---- 3. upgrade -------------------------------------------------------------
publish v2 good; deploy
check "upgrade: current -> v2"       test "$(cur)" = v2
check "upgrade: v2 is what runs"     test "$(running)" = v2
check "upgrade: still active"        systemctl is-active --quiet pipo.service

# ---- 4. bad build is rolled back -------------------------------------------
publish v3 crash; deploy
check "bad build: rolled back to v2"          test "$(cur)" = v2
check "bad build: pipo.service active again"  systemctl is-active --quiet pipo.service
check "bad build: v2 is what runs"            test "$(running)" = v2
check "bad build: recorded as rejected"       test -s "$H/state/rejected"

# ---- 5. rejected build is not retried --------------------------------------
t1=$(systemctl show -p ActiveEnterTimestampMonotonic --value pipo.service)
deploy
check "rejected build is not redeployed" \
    test "$(systemctl show -p ActiveEnterTimestampMonotonic --value pipo.service)" = "$t1"

# ---- 6. recovery with a fixed build ----------------------------------------
publish v4 good; deploy
check "fixed build deploys: current -> v4"  test "$(cur)" = v4
check "release pruning keeps at most 2" test "$(ls -1 "$H/releases" | wc -l)" -le 2

# ---- 7. the real Debian 12 build (optional) --------------------------------
# PIPO_REAL_TARBALL=/path/to/pipo-debian12-x86_64.tar.gz exercises the actual
# binary: its shared libraries resolve, it starts under the sandbox and creates
# its SQLite db. pipo exits as soon as it has no live transport, so give it an
# IRC transport pointed at a local listener that just holds connections open.
if [ -n "${PIPO_REAL_TARBALL:-}" ]; then
    command -v nc >/dev/null || fail "netcat missing (needed for the fake IRC listener)"
    systemd-run --quiet --unit=fake-irc nc -dlk 127.0.0.1 6667
    cat >"$H/etc/config.json" <<'JSON'
{"buses":[{"id":"main"}],
 "transports":[{"transport":"IRC","nickname":"pipo-ci","server":"127.0.0.1:6667",
                "use_tls":false,"img_root":"unused","channel_mapping":{"#ci":"main"}}]}
JSON
    chown pipo:pipo "$H/etc/config.json"; chmod 600 "$H/etc/config.json"
    real=$(tar -xzOf "$PIPO_REAL_TARBALL" pipo/VERSION)
    cp "$PIPO_REAL_TARBALL" "$FEED/$ASSET"
    (cd "$FEED" && sha256sum "$ASSET" >"$ASSET.sha256"); chmod -R a+rX "$FEED"
    deploy
    check "real build: current -> its commit ($real)"  test "$(cur)" = "$real"
    check "real build: pipo.service is active"         systemctl is-active --quiet pipo.service
    pid=$(systemctl show -p MainPID --value pipo.service)
    check "real build: main process is the deployed binary" \
        test "$(readlink -f /proc/$pid/exe)" = "$(readlink -f "$H/current/pipo")"
    check "real build: all shared libraries resolve" \
        bash -c '! ldd "$0" | grep -q "not found"' "$H/current/pipo"
    check "real build: created its SQLite db inside the sandbox" test -s "$H/state/pipo.sqlite3"
    check "real build: db is owned by pipo" test "$(stat -c %U "$H/state/pipo.sqlite3")" = pipo
    systemctl stop fake-irc
fi

echo "all $pass checks passed"
