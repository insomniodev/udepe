#!/usr/bin/env bash
# Runs a relay under steady load with churning clients for a fixed time and
# checks what only shows over time: memory that grows, descriptors that are
# not given back, replies that go astray, and whether traffic recovers after
# the upstream has been away. Prints one key=value line per segment and a
# verdict; exits 1 if a check failed.
#
#   bench/soak.sh > soak.txt
#
# Tunables (environment): DURATION (seconds, default 3600), SEGMENT (seconds
# of load per report line), PPS, CLIENTS, CHURN (seconds a client socket
# lives), OUTAGE_SECS (how long the upstream is away, in the middle segment),
# ECHO_PORT (the upstream's UDP port, free and outside the ephemeral range, so
# that no session can take it while the upstream is away),
# MAX_LOSS_PPM (loss tolerated in a segment without outage, beyond what the
# kernel reports having dropped for lack of buffer space or CPU time).
set -euo pipefail
cd "$(dirname "$0")/.."

DURATION=${DURATION:-3600}
SEGMENT=${SEGMENT:-60}
PPS=${PPS:-5000}
CLIENTS=${CLIENTS:-200}
CHURN=${CHURN:-10}
OUTAGE_SECS=${OUTAGE_SECS:-20}
ECHO_PORT=${ECHO_PORT:-19000}
MAX_LOSS_PPM=${MAX_LOSS_PPM:-1000}
# Short, so that the sessions of replaced clients close within a segment and
# the descriptor count at the end can be compared with the one at the start.
IDLE_TIMEOUT=5
UNANSWERED_TIMEOUT=2

segments=$((DURATION / SEGMENT))
if [ "$segments" -lt 4 ]; then
    echo "DURATION must be at least four times SEGMENT" >&2
    exit 2
fi

cargo build --release --locked -p udepe -p udepe-bench >&2
bin=${CARGO_TARGET_DIR:-target}/release
tmp=$(mktemp -d)
echo_pid='' relay_pid='' load='' away=''
cleanup() {
    kill $echo_pid $relay_pid $load $away 2>/dev/null || true
    rm -rf "$tmp"
}
trap cleanup EXIT

# Prints the value of a key in a line of key=value pairs.
field() { tr ' ' '\n' <<<"$1" | sed -n "s/^$2=//p"; }

# Waits for the "listening on" line in a stderr file and prints the port.
port_of() {
    for _ in $(seq 100); do
        if port=$(sed -n '1s/.*listening on .*:\([0-9]*\)$/\1/p' "$1") && [ -n "$port" ]; then
            echo "$port"
            return
        fi
        sleep 0.05
    done
    echo "no listening line in $1" >&2
    exit 1
}

# Starts the echo upstream and sets echo_pid.
start_echo() {
    "$bin/udepe-bench" echo "$ECHO_PORT" 2>"$tmp/echo.err" &
    echo_pid=$!
    port_of "$tmp/echo.err" >/dev/null
}

# Datagrams the kernel has dropped at any UDP socket of the host.
kernel_drops() {
    awk '/^Udp:/ { if (!n) { n = split($0, head) } else { split($0, val) } }
        END { for (i = 2; i <= n; i++) if (head[i] == "InErrors") print val[i] }' /proc/net/snmp
}

fds() { find "/proc/$relay_pid/fd" -mindepth 1 | wc -l; }
rss_kb() { awk '/^VmRSS/ { print $2 }' "/proc/$relay_pid/status"; }

# Asks the relay for a stats line and prints it.
stats() {
    local before
    before=$(grep -c '^stats: ' "$tmp/relay.err" || true)
    kill -USR1 "$relay_pid"
    for _ in $(seq 100); do
        if [ "$(grep -c '^stats: ' "$tmp/relay.err" || true)" -gt "$before" ]; then
            grep '^stats: ' "$tmp/relay.err" | tail -1
            return
        fi
        sleep 0.05
    done
    echo "no stats line from the relay" >&2
    exit 1
}

start_echo
"$bin/udepe" listen 0 --bind 127.0.0.1 --forward 127.0.0.1 "$ECHO_PORT" --output none \
    --idle-timeout "$IDLE_TIMEOUT" --unanswered-timeout "$UNANSWERED_TIMEOUT" \
    2>"$tmp/relay.err" &
relay_pid=$!
port=$(port_of "$tmp/relay.err")
idle_fds=$(fds)

echo "commit=$(git rev-parse --short HEAD) duration=$DURATION segment=$SEGMENT pps=$PPS" \
    "clients=$CLIENTS churn=$CHURN outage_secs=$OUTAGE_SECS idle_fds=$idle_fds"

failures=()
outage=$((segments / 2))
rss_early=0 rss_late=0
for segment in $(seq "$segments"); do
    if [ "$segment" -eq "$outage" ]; then
        # The upstream goes away a quarter into the segment and comes back
        # on the same port.
        (
            sleep $((SEGMENT / 4))
            kill "$echo_pid"
        ) &
        away=$!
    fi
    drops=$(kernel_drops)
    "$bin/udepe-bench" load 127.0.0.1 "$port" --rate "$PPS" --clients "$CLIENTS" \
        --churn "$CHURN" --duration "$SEGMENT" >"$tmp/report" &
    load=$!
    if [ "$segment" -eq "$outage" ]; then
        wait "$away"
        away=''
        sleep "$OUTAGE_SECS"
        start_echo
    fi
    wait "$load" || failures+=("segment $segment: the generator failed")
    load=''
    if ! kill -0 "$relay_pid" 2>/dev/null; then
        failures+=("segment $segment: the relay is gone")
        break
    fi
    report=$(cat "$tmp/report")
    rss=$(rss_kb)
    drops=$(($(kernel_drops) - drops))
    echo "segment=$segment outage=$((segment == outage)) $report rss_kb=$rss fds=$(fds)" \
        "kernel_drops=$drops"

    for astray in misrouted corrupt duplicated; do
        if [ "$(field "$report" "$astray")" -ne 0 ]; then
            failures+=("segment $segment: $astray=$(field "$report" "$astray")")
        fi
    done
    if [ "$segment" -ne "$outage" ]; then
        # A stalled host overflows socket buffers, which the kernel counts;
        # loss beyond that would be the relay's.
        lost=$(field "$report" lost) sent=$(field "$report" sent)
        if [ $(((lost - drops) * 1000000)) -gt $((sent * MAX_LOSS_PPM)) ]; then
            failures+=("segment $segment: lost $lost of $sent, $drops of them in the kernel")
        fi
    fi
    # Memory is compared between the end of the first quarter, when every
    # table has reached its working size, and the end of the run.
    [ "$segment" -eq $((segments / 4)) ] && rss_early=$rss
    rss_late=$rss
done

if kill -0 "$relay_pid" 2>/dev/null; then
    # Every session has expired once both timeouts have passed twice over.
    sleep $((2 * IDLE_TIMEOUT + 2))
    final=$(stats)
    end_fds=$(fds)
    echo "$final"
    echo "rss_early_kb=$rss_early rss_late_kb=$rss_late end_fds=$end_fds"
    # Growth of more than a tenth, and of more than 512 kB, is a leak and
    # not noise.
    if [ $((rss_late - rss_early)) -gt 512 ] && [ $((rss_late * 10)) -gt $((rss_early * 11)) ]; then
        failures+=("memory grew from $rss_early kB to $rss_late kB")
    fi
    if [ "$end_fds" -ne "$idle_fds" ]; then
        failures+=("$end_fds descriptors open after the load, $idle_fds before")
    fi
    if [ "$(field "$final" sessions)" -ne 0 ]; then
        failures+=("sessions=$(field "$final" sessions) after every client has gone")
    fi
fi

if [ ${#failures[@]} -eq 0 ]; then
    echo "soak=pass"
else
    printf 'failed: %s\n' "${failures[@]}"
    echo "soak=fail"
    exit 1
fi
