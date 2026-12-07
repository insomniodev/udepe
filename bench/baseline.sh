#!/usr/bin/env bash
# Measures udepe on this host: the offered rate at which loss begins, then
# latency, CPU, memory and descriptors at a fixed reference rate. Prints
# key=value lines; docs/baseline.md explains how to read them.
#
#   bench/baseline.sh > results.txt
#
# Tunables (environment): RELAY_CPU, LOAD_CPUS (taskset lists), STEP_SECS,
# RUN_SECS, RUNS, CLIENTS, START_PPS, MAX_PPS, REF_PPS.
set -euo pipefail
cd "$(dirname "$0")/.."

RELAY_CPU=${RELAY_CPU:-0}
LOAD_CPUS=${LOAD_CPUS:-1}
STEP_SECS=${STEP_SECS:-5}
RUN_SECS=${RUN_SECS:-20}
RUNS=${RUNS:-3}
CLIENTS=${CLIENTS:-100}
START_PPS=${START_PPS:-5000}
MAX_PPS=${MAX_PPS:-2000000}
REF_PPS=${REF_PPS:-10000}

cargo build --release --locked -p udepe -p udepe-bench >&2
bin=${CARGO_TARGET_DIR:-target}/release
tmp=$(mktemp -d)
pids=()
cleanup() {
    kill "${pids[@]}" 2>/dev/null || true
    rm -rf "$tmp"
}
trap cleanup EXIT

# Prints a sysctl, or "unreadable" where the host hides it.
setting() { cat "/proc/sys/$1" 2>/dev/null | tr '\t' ' ' || echo unreadable; }

# Prints one counter of the Udp line in /proc/net/snmp.
udp_counter() {
    awk -v name="$1" '/^Udp:/ { if (!n) { n = split($0, head) } else { split($0, val) } }
        END { for (i = 2; i <= n; i++) if (head[i] == name) print val[i] }' /proc/net/snmp
}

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

# Starts the system under test and sets SUT (pid) and PORT.
# $1: echo | listen | relay, $2: null | pipe (where its stdout goes).
# "echo" is the generator against the echo upstream alone: the ceiling of
# the measuring tools, which a relay scenario cannot exceed.
start() {
    local forward=()
    if [ "$1" != listen ]; then
        taskset -c "$LOAD_CPUS" "$bin/udepe-bench" echo 0 2>"$tmp/echo.err" &
        pids+=($!)
        if [ "$1" = echo ]; then
            SUT=$!
            PORT=$(port_of "$tmp/echo.err")
            return
        fi
        forward=(--forward 127.0.0.1 "$(port_of "$tmp/echo.err")")
    fi
    if [ "$2" = pipe ]; then
        taskset -c "$RELAY_CPU" "$bin/udepe" listen 0 --bind 127.0.0.1 "${forward[@]}" \
            2>"$tmp/sut.err" > >(cat >/dev/null) &
    else
        taskset -c "$RELAY_CPU" "$bin/udepe" listen 0 --bind 127.0.0.1 "${forward[@]}" \
            2>"$tmp/sut.err" >/dev/null &
    fi
    SUT=$!
    pids+=("$SUT")
    PORT=$(port_of "$tmp/sut.err")
}

stop() {
    kill "${pids[@]}" 2>/dev/null || true
    wait "${pids[@]}" 2>/dev/null || true
    pids=()
}

# Runs the generator and prints its report. $1: scenario, $2: rate,
# $3: seconds, rest: extra generator options.
load() {
    local replies=()
    [ "$1" = listen ] && replies=(--no-replies)
    taskset -c "$LOAD_CPUS" "$bin/udepe-bench" load 127.0.0.1 "$PORT" --rate "$2" --duration "$3" \
        --clients "$CLIENTS" "${replies[@]}" "${@:4}"
}

# Datagrams lost in a run: the generator's count for a relay, the kernel's
# receive errors for a plain listener, which sends nothing back.
lost_in() {
    if [ "$1" = listen ]; then echo "$3"; else field "$2" lost; fi
}

# Runs one step at a rate and says how it went: clean, loss (more than
# 0.1% lost) or generator (the generator could not hold the schedule).
# $1: scenario, $2: rate, rest: extra generator options.
step() {
    local before report
    before=$(udp_counter InErrors)
    report=$(load "$1" "$2" "$STEP_SECS" "${@:3}")
    if [ "$(field "$report" achieved_pps)" -lt $(($2 * 98 / 100)) ]; then
        echo generator
    elif [ $(($(lost_in "$1" "$report" $(($(udp_counter InErrors) - before))) * 1000)) \
        -gt "$(field "$report" sent)" ]; then
        echo loss
    else
        echo clean
    fi
    sleep 1
}

# Steps the offered rate up by half until a step fails, then narrows the
# gap between the last clean rate and the failing one three times, to
# about 5%. Prints the highest clean rate and why the next one failed.
onset() {
    local scenario=$1 rate=$START_PPS clean=0 fail=0 why=ceiling result
    shift
    while [ "$rate" -le "$MAX_PPS" ]; do
        result=$(step "$scenario" "$rate" "$@")
        if [ "$result" != clean ]; then
            fail=$rate why=$result
            break
        fi
        clean=$rate
        rate=$((rate * 3 / 2))
    done
    if [ "$fail" -gt 0 ] && [ "$clean" -gt 0 ]; then
        for _ in 1 2 3; do
            rate=$(((clean + fail) / 2))
            result=$(step "$scenario" "$rate" "$@")
            if [ "$result" = clean ]; then clean=$rate; else fail=$rate why=$result; fi
        done
    fi
    echo "$clean $why"
}

# CPU ticks the process has used so far.
ticks() { awk '{ print $14 + $15 }' "/proc/$1/stat"; }

# One scenario: finds the loss onset, then measures RUNS times at the
# reference rate. $1: echo | listen | relay, $2: null | pipe,
# $3: payload size, $4: churn seconds or 0.
scenario() {
    local kind=$1 sink=$2 size=$3 churn=$4 extra=(--size "$3")
    [ "$churn" != 0 ] && extra+=(--churn "$churn")
    start "$kind" "$sink"
    local clean why
    read -r clean why < <(onset "$kind" "${extra[@]}")
    local label="scenario=$kind sink=$sink size=$size clients=$CLIENTS churn=$churn"
    echo "$label onset_pps=$clean limited_by=$why"
    for run in $(seq "$RUNS"); do
        local t0 in0 rcv0 snd0 fds gen
        t0=$(ticks "$SUT")
        in0=$(udp_counter InErrors) rcv0=$(udp_counter RcvbufErrors) snd0=$(udp_counter SndbufErrors)
        load "$kind" "$REF_PPS" "$RUN_SECS" "${extra[@]}" >"$tmp/report" &
        gen=$!
        sleep $((RUN_SECS / 2))
        fds=$(find "/proc/$SUT/fd" -mindepth 1 | wc -l)
        wait "$gen"
        echo "$label run=$run $(cat "$tmp/report")" \
            "cpu_pct=$((($(ticks "$SUT") - t0) * 100 / $(getconf CLK_TCK) / RUN_SECS))" \
            "rss_kb=$(awk '/^VmRSS/ { print $2 }' "/proc/$SUT/status")" \
            "hwm_kb=$(awk '/^VmHWM/ { print $2 }' "/proc/$SUT/status")" \
            "fds=$fds" \
            "in_errors=$(($(udp_counter InErrors) - in0))" \
            "rcvbuf_errors=$(($(udp_counter RcvbufErrors) - rcv0))" \
            "sndbuf_errors=$(($(udp_counter SndbufErrors) - snd0))"
        sleep 1
    done
    stop
}

echo "host=$(hostname) kernel=$(uname -r) cpus=$(nproc)" \
    "cpu_model=\"$(sed -n 's/^model name[^:]*: //p' /proc/cpuinfo | head -1)\"" \
    "mem_kb=$(awk '/^MemTotal/ { print $2 }' /proc/meminfo)"
echo "rustc=\"$(rustc --version)\" commit=$(git rev-parse --short HEAD)" \
    "relay_cpu=$RELAY_CPU load_cpus=$LOAD_CPUS nofile=$(ulimit -n)"
echo "rmem_max=$(setting net/core/rmem_max) rmem_default=$(setting net/core/rmem_default)" \
    "wmem_max=$(setting net/core/wmem_max) wmem_default=$(setting net/core/wmem_default)"
echo "port_range=\"$(setting net/ipv4/ip_local_port_range)\"" \
    "reserved_ports=\"$(setting net/ipv4/ip_local_reserved_ports)\"" \
    "conntrack=$([ -d /sys/module/nf_conntrack ] && echo loaded || echo absent)"

scenario echo null 200 0
scenario listen null 200 0
scenario listen pipe 200 0
scenario relay null 200 0
scenario relay pipe 200 0
scenario relay null 1200 0
scenario relay null 200 5
