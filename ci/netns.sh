#!/usr/bin/env bash
# Qualifies the relay over real links: three network namespaces (clients,
# relay, upstream) joined by two veth pairs, so the relay listens on one
# network and forwards to another, and either link can be impaired. Each
# scenario runs on a fresh topology and prints `ok <name>` or
# `FAIL <name>: <what was observed>`; the script exits 1 if any failed.
# Needs root.
#
#   sudo ci/netns.sh [dir]
#
# dir holds udepe and udepe-bench (default target/release).
# Tunables (environment): OFFLOAD=on|off (default on; off starts every relay
# with --no-offload).
set -euo pipefail

bin=$(cd "${1:-$(dirname "$0")/../target/release}" && pwd)
OFFLOAD=${OFFLOAD:-on}
case $OFFLOAD in
on) offload=() ;;
off) offload=(--no-offload) ;;
*)
    echo "OFFLOAD must be on or off: $OFFLOAD" >&2
    exit 2
    ;;
esac
if [ "$(id -u)" != 0 ]; then
    echo "needs root" >&2
    exit 2
fi
for tool in udepe udepe-bench; do
    if [ ! -x "$bin/$tool" ]; then
        echo "missing $bin/$tool" >&2
        exit 2
    fi
done

# Namespace names carry the script's pid, so parallel runs do not collide.
# Interface names live inside the namespaces and need no prefix.
prefix=udepe-ci-$$
NS_C=$prefix-clients
NS_R=$prefix-relay
NS_U=$prefix-upstream
# Addresses from 198.18.0.0/15, the range reserved for benchmarking: the
# clients' link is 198.18.1.0/24, the upstream link 198.18.2.0/24.
RELAY_ADDR=198.18.1.1
RELAY_PORT=4000
ECHO_ADDR=198.18.2.2
ECHO_PORT=5000

tmp=$(mktemp -d)
cleanup() {
    teardown
    rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Builds the three namespaces and both links, all up.
setup() {
    local ns
    for ns in "$NS_C" "$NS_R" "$NS_U"; do
        ip netns add "$ns"
        ip -n "$ns" link set lo up
    done
    ip -n "$NS_C" link add c0 type veth peer name rc netns "$NS_R"
    ip -n "$NS_R" link add ru type veth peer name u0 netns "$NS_U"
    ip -n "$NS_C" addr add 198.18.1.2/24 dev c0
    ip -n "$NS_R" addr add "$RELAY_ADDR/24" dev rc
    ip -n "$NS_R" addr add 198.18.2.1/24 dev ru
    ip -n "$NS_U" addr add "$ECHO_ADDR/24" dev u0
    ip -n "$NS_C" link set c0 up
    ip -n "$NS_R" link set rc up
    ip -n "$NS_R" link set ru up
    ip -n "$NS_U" link set u0 up
}

# Kills every process in the namespaces and removes them, with their links.
teardown() {
    local ns pid
    for ns in "$NS_C" "$NS_R" "$NS_U"; do
        [ -e "/run/netns/$ns" ] || continue
        for pid in $(ip netns pids "$ns" 2>/dev/null); do
            kill -9 "$pid" 2>/dev/null || true
        done
        ip netns del "$ns" 2>/dev/null || true
    done
}

# Prints the value of a key in a line of key=value pairs.
field() { tr ' ' '\n' <<<"$1" | sed -n "s/^$2=//p"; }

# Waits for the "listening on" line in a stderr file.
listening() {
    for _ in $(seq 100); do
        grep -q 'listening on' "$1" && return
        sleep 0.05
    done
    echo "no listening line in $1:" >&2
    cat "$1" >&2
    return 1
}

# Succeeds while process $1 runs; an exited child that is not yet reaped
# counts as gone.
alive() {
    local state
    state=$(awk '{ print $3 }' "/proc/$1/stat" 2>/dev/null) || return 1
    [ -n "$state" ] && [ "$state" != Z ]
}

# Starts the echo upstream.
start_echo() {
    ip netns exec "$NS_U" "$bin/udepe-bench" echo "$ECHO_PORT" --bind "$ECHO_ADDR" 2>"$tmp/echo.err" &
    listening "$tmp/echo.err"
}

# Starts the relay with extra options $@ and sets RELAY (pid). `ip netns
# exec` execs the command, so the pid is the relay's own and signals reach it.
start_relay() {
    ip netns exec "$NS_R" "$bin/udepe" listen "$RELAY_PORT" --bind "$RELAY_ADDR" \
        --forward "$ECHO_ADDR" "$ECHO_PORT" --output none "${offload[@]}" "$@" \
        2>"$tmp/relay.err" >/dev/null &
    RELAY=$!
    listening "$tmp/relay.err"
}

# Runs the generator from the clients' namespace and prints its report.
# $@: generator options.
load() { ip netns exec "$NS_C" "$bin/udepe-bench" load "$RELAY_ADDR" "$RELAY_PORT" "$@"; }

# Starts the generator in the background, its report discarded, and sets
# GEN to its own pid, so that killing GEN stops it.
start_load() {
    ip netns exec "$NS_C" "$bin/udepe-bench" load "$RELAY_ADDR" "$RELAY_PORT" "$@" >/dev/null &
    GEN=$!
}

# Asks the relay for a stats line with SIGUSR1 and prints it once written.
stats() {
    local before
    before=$(grep -c '^stats: ' "$tmp/relay.err" || true)
    kill -USR1 "$RELAY"
    for _ in $(seq 100); do
        if [ "$(grep -c '^stats: ' "$tmp/relay.err" || true)" -gt "$before" ]; then
            grep '^stats: ' "$tmp/relay.err" | tail -n 1
            return
        fi
        sleep 0.05
    done
    echo "no stats line after SIGUSR1" >&2
    return 1
}

# Sum of the relay's failed forwards, whatever the cause, in a stats line.
forward_failures() {
    local sum=0 cause
    for cause in dropped refused unreachable oversized other; do
        sum=$((sum + $(field "$1" "forward_$cause")))
    done
    echo "$sum"
}

# The upstream's refusals in a stats line: a refusal is reported on the
# session's socket, to whichever of its next receive and next send comes
# first.
refusals() { echo $(($(field "$1" upstream_refusals) + $(field "$1" forward_refused))); }

# Prints " name=value" for each named field of report $1 that is not 0,
# and " sent=0" if nothing was sent, which would make the rest vacuous.
faults() {
    local report=$1 name value
    shift
    [ "$(field "$report" sent)" -gt 0 ] || printf ' sent=0'
    for name; do
        value=$(field "$report" "$name")
        [ "$value" = 0 ] || printf ' %s=%s' "$name" "${value:-missing}"
    done
}

# Prints the verdict of scenario $1; $2 lists what went wrong, if anything.
verdict() {
    if [ -z "$2" ]; then echo "ok $1"; else echo "FAIL $1:$2"; fi
}

# Applies netem with options $@ to the relay's end of the upstream link,
# which delays or drops datagrams on their way to the upstream only.
impair() { tc -n "$NS_R" qdisc add dev ru root netem "$@"; }

# A rate low enough that a stalled runner does not overflow a socket buffer:
# on clean links nothing may be lost.
scenario_integrity() {
    local bad="" size report found
    start_echo
    start_relay
    for size in 64 1200; do
        report=$(load --rate 500 --clients 100 --duration 10 --size "$size")
        found=$(faults "$report" lost duplicated misrouted corrupt)
        [ -z "$found" ] || bad+=" size $size:$found"
    done
    verdict integrity "$bad"
}

scenario_isolation() {
    local report
    start_echo
    start_relay
    report=$(load --rate 2000 --clients 200 --duration 10 --churn 2)
    verdict isolation "$(faults "$report" misrouted corrupt)"
}

scenario_impaired() {
    local report bad lost sent
    impair delay 50ms loss 1%
    start_echo
    start_relay
    report=$(load --rate 2000 --clients 100 --duration 10)
    bad=$(faults "$report" misrouted corrupt duplicated)
    lost=$(field "$report" lost) sent=$(field "$report" sent)
    [ $((lost * 100)) -lt $((sent * 5)) ] || bad+=" lost=$lost of sent=$sent"
    alive "$RELAY" || bad+=" relay exited"
    verdict impaired "$bad"
}

# The generator waits GRACE (500 ms in load.rs) after the last send is due.
# The delay applies one way only, so a reply takes 300 ms plus the clean
# round trip, leaving 200 ms of margin; at 100 pps netem holds about 30
# datagrams, far below its default limit of 1000. lost=0 is therefore sound.
scenario_delayed_replies() {
    local report
    impair delay 300ms
    start_echo
    start_relay
    report=$(load --rate 100 --clients 10 --duration 5)
    verdict delayed-replies "$(faults "$report" misrouted lost)"
}

# Without an upstream, then without a link to it. One generator run spans
# both phases, so the sessions open while the link is up: a session opened
# without a route fails to open and is not a forward failure.
scenario_upstream_down() {
    local bad="" s0 s1 s2 report
    start_relay
    s0=$(stats)
    start_load --rate 200 --clients 20 --duration 30
    sleep 2
    s1=$(stats)
    [ "$(refusals "$s1")" -gt "$(refusals "$s0")" ] ||
        bad+=" refusals stayed $(refusals "$s1") without an upstream"
    alive "$RELAY" || bad+=" relay exited without an upstream"

    # Down on the relay's end removes its route to the upstream, so sends
    # fail there rather than vanish on the wire.
    ip -n "$NS_R" link set ru down
    sleep 2
    s2=$(stats)
    [ "$(forward_failures "$s2")" -gt "$(forward_failures "$s1")" ] ||
        bad+=" forward failures stayed $(forward_failures "$s2") with the link down"
    alive "$RELAY" || bad+=" relay exited with the link down"
    kill "$GEN" 2>/dev/null || true
    wait "$GEN" 2>/dev/null || true

    ip -n "$NS_R" link set ru up
    start_echo
    report=$(load --rate 200 --clients 20 --duration 3)
    [ "$(field "$report" received)" -gt 0 ] || bad+=" no replies once restored"
    bad+=$(faults "$report" misrouted)
    verdict upstream-down "$bad"
}

scenario_capacity() {
    local bad report s
    start_echo
    start_relay --max-sessions 50
    report=$(load --rate 1000 --clients 100 --duration 5)
    s=$(stats)
    bad=$(faults "$report" misrouted)
    [ "$(field "$report" received)" -gt 0 ] || bad+=" received=0"
    [ "$(field "$s" sessions_peak)" = 50 ] || bad+=" sessions_peak=$(field "$s" sessions_peak)"
    [ "$(field "$s" sessions_refused)" -gt 0 ] || bad+=" sessions_refused=0"
    verdict capacity "$bad"
}

# The relay sends unfragmented, sized against the outgoing interface, so a
# datagram over the upstream link's MTU fails locally and is counted.
scenario_reduced_mtu() {
    local bad="" s0 s1 report found
    ip -n "$NS_R" link set ru mtu 1280
    ip -n "$NS_U" link set u0 mtu 1280
    start_echo
    start_relay
    s0=$(stats)
    load --rate 100 --clients 10 --duration 3 --size 1400 >/dev/null
    s1=$(stats)
    [ "$(field "$s1" forward_oversized)" -gt "$(field "$s0" forward_oversized)" ] ||
        bad+=" forward_oversized stayed $(field "$s1" forward_oversized) at 1400 bytes"
    alive "$RELAY" || bad+=" relay exited"
    report=$(load --rate 100 --clients 10 --duration 3 --size 1200)
    found=$(faults "$report" lost)
    [ -z "$found" ] || bad+=" at 1200 bytes:$found"
    verdict reduced-mtu "$bad"
}

scenario_shutdown() {
    local bad="" status=0 last
    start_echo
    start_relay
    start_load --rate 2000 --clients 100 --duration 5
    sleep 1
    kill -TERM "$RELAY"
    for _ in $(seq 60); do
        alive "$RELAY" || break
        sleep 0.05
    done
    if alive "$RELAY"; then
        bad+=" still running 3 s after SIGTERM"
    else
        wait "$RELAY" || status=$?
        [ "$status" = 0 ] || bad+=" exit status $status"
        last=$(tail -n 1 "$tmp/relay.err")
        [[ $last == "stats: "* ]] || bad+=" last stderr line: $last"
    fi
    kill "$GEN" 2>/dev/null || true
    wait "$GEN" 2>/dev/null || true
    verdict shutdown "$bad"
}

failed=0
for name in integrity isolation impaired delayed-replies upstream-down capacity \
    reduced-mtu shutdown; do
    setup
    # A command that fails unexpectedly ends the scenario, not the script.
    set +e
    (
        set -e
        "scenario_${name//-/_}"
    ) >"$tmp/verdict"
    status=$?
    set -e
    teardown
    line=$(grep -m 1 -E "^(ok|FAIL) $name" "$tmp/verdict" || true)
    [ -n "$line" ] || line="FAIL $name: stopped with status $status"
    echo "$line"
    if [[ $line != "ok "* ]]; then
        failed=1
        if [ -s "$tmp/relay.err" ]; then
            echo "relay stderr of $name:" >&2
            tail -n 20 "$tmp/relay.err" >&2
        fi
    fi
    rm -f "$tmp"/*.err
done
exit $failed
