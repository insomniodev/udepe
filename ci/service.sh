#!/usr/bin/env bash
# Qualifies dist/udepe.service: installed with test ports, the unit starts,
# relays a datagram to an echo upstream and back, and stops within its
# TimeoutStopSec with result success. Prints `ok service`, `FAIL service: ...`
# (exit 1), or `skip service: no systemd` (exit 0) where PID 1 is not
# systemd. Needs root; refuses to overwrite an installed udepe, and removes
# everything it installed on exit.
#
#   sudo ci/service.sh [dir]
#
# dir holds udepe and udepe-bench (default target/release).
# Tunables (environment): LISTEN_PORT (default 47000), ECHO_PORT (default
# 47001), both free UDP ports on the host.
set -euo pipefail

if [ "$(cat /proc/1/comm 2>/dev/null)" != systemd ]; then
    echo "skip service: no systemd"
    exit 0
fi
repo=$(cd "$(dirname "$0")/.." && pwd)
bin=$(cd "${1:-$repo/target/release}" && pwd)
LISTEN_PORT=${LISTEN_PORT:-47000}
ECHO_PORT=${ECHO_PORT:-47001}
unit=udepe.service
binary=/usr/local/bin/udepe
unit_file=/etc/systemd/system/$unit
dropin=/etc/systemd/system/$unit.d

fail() {
    echo "FAIL service: $*"
    exit 1
}

[ "$(id -u)" = 0 ] || fail "needs root"
for tool in udepe udepe-bench; do
    [ -x "$bin/$tool" ] || fail "missing $bin/$tool"
done
[ -f "$repo/dist/$unit" ] || fail "missing dist/$unit"
for path in "$binary" "$unit_file" "$dropin"; do
    [ ! -e "$path" ] || fail "$path already exists"
done

tmp=$(mktemp -d)
installed=()
echo_pid=
cleanup() {
    if [ ${#installed[@]} -gt 0 ]; then
        systemctl stop "$unit" 2>/dev/null || true
        systemctl reset-failed "$unit" 2>/dev/null || true
        rm -rf "${installed[@]}"
        systemctl daemon-reload || true
    fi
    [ -z "$echo_pid" ] || kill "$echo_pid" 2>/dev/null || true
    rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# The unit's ExecStart with the test ports in place of its own.
exec_start=$(sed -n 's/^ExecStart=//p' "$repo/dist/$unit" |
    sed -e "s/ listen 5000 / listen $LISTEN_PORT /" \
        -e "s/ --forward 127\.0\.0\.1 5001 / --forward 127.0.0.1 $ECHO_PORT /")
[[ $exec_start == *" listen $LISTEN_PORT --forward 127.0.0.1 $ECHO_PORT "* ]] ||
    fail "unexpected ExecStart in dist/$unit: $exec_start"

installed+=("$binary")
install -m 0755 "$bin/udepe" "$binary"
installed+=("$unit_file")
install -m 0644 "$repo/dist/$unit" "$unit_file"
installed+=("$dropin")
mkdir "$dropin"
# The empty ExecStart= clears the unit's own before the replacement.
printf '[Service]\nExecStart=\nExecStart=%s\n' "$exec_start" >"$dropin/ports.conf"
systemctl daemon-reload

"$bin/udepe-bench" echo "$ECHO_PORT" --bind 127.0.0.1 2>"$tmp/echo.err" &
echo_pid=$!
for _ in $(seq 100); do
    grep -q 'listening on' "$tmp/echo.err" && break
    sleep 0.05
done
grep -q 'listening on' "$tmp/echo.err" || fail "echo upstream did not start: $(cat "$tmp/echo.err")"

timeout 30 systemctl start "$unit" || fail "systemctl start failed"
# Type=exec reports the start once the binary runs; the port is bound later.
for _ in $(seq 100); do
    [ -z "$(ss -Hlun "sport = :$LISTEN_PORT")" ] || break
    sleep 0.05
done
systemctl is-active --quiet "$unit" ||
    fail "not active after start: $(systemctl is-active "$unit" || true)"
[ -n "$(ss -Hlun "sport = :$LISTEN_PORT")" ] || fail "nothing listens on UDP port $LISTEN_PORT"

report=$("$bin/udepe-bench" load 127.0.0.1 "$LISTEN_PORT" --rate 10 --duration 1)
field() { tr ' ' '\n' <<<"$1" | sed -n "s/^$2=//p"; }
[ "$(field "$report" received)" -gt 0 ] && [ "$(field "$report" lost)" = 0 ] ||
    fail "datagrams did not come back: $report"

start=$(date +%s%N)
timeout 10 systemctl stop "$unit" || fail "systemctl stop failed or hung"
elapsed_ms=$((($(date +%s%N) - start) / 1000000))
[ "$elapsed_ms" -le 5000 ] || fail "stopping took ${elapsed_ms} ms"
result=$(systemctl show -p Result --value "$unit")
[ "$result" = success ] || fail "result after stop: $result"

echo "ok service"
