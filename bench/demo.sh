#!/usr/bin/env bash
# Opens a tmux window "udepe" in the current tmux session, with the
# components running together:
#   top:    load generator -> relay (:9999) -> echo upstream (:19000),
#           replies routed back; under echo, the relay's upstream sockets
#   bottom: periodic sender -> plain listener (:9998)
# Uses UDP ports 9998, 9999 and 19000 on 127.0.0.1.
#
#   bench/demo.sh
#
# Close it with: tmux kill-window -t udepe
set -euo pipefail
cd "$(dirname "$0")/.."
repo=$PWD

if [ -z "${TMUX:-}" ]; then
    echo "run this inside tmux" >&2
    exit 2
fi
cargo build --locked -q -p udepe -p udepe-bench
bin=$(realpath "${CARGO_TARGET_DIR:-target}/debug")

# One script per pane, run under bash whatever tmux's shell is; the pane
# stays open after its command exits.
dir=$(mktemp -d "${TMPDIR:-/tmp}/udepe-demo.XXXX")
pane() {
    printf '%s\necho "[exited $?]"; exec bash\n' "$2" >"$dir/$1.sh"
    echo "bash $dir/$1.sh"
}

# Top row, left to right, follows a datagram: load -> relay -> echo (with the
# relay's upstream sockets under it). Bottom row: sender -> listener.
w=$(tmux new-window -d -P -F '#{window_id}' -n udepe -c "$repo" \
    "$(pane load "sleep 1; while :; do $bin/udepe-bench load 127.0.0.1 9999 --rate 50 \
--clients 4 --churn 4 --duration 8 | fold -s -w \$COLUMNS; echo; done")")
load=$(tmux display -p -t "$w" '#{pane_id}')
sender=$(tmux split-window -d -P -F '#{pane_id}' -t "$load" -v -l 30% -c "$repo" \
    "$(pane sender "sleep 1; i=0; while :; do i=\$((i+1)); \
$bin/udepe send 127.0.0.1 9998 \"hello #\$i at \$(date +%T)\"; echo \"sent #\$i\"; sleep 2; done")")
listener=$(tmux split-window -d -P -F '#{pane_id}' -t "$sender" -h -l 50% -c "$repo" \
    "$(pane listener "$bin/udepe listen 9998 --bind 127.0.0.1 --output escaped --stats-interval 10")")
relay=$(tmux split-window -d -P -F '#{pane_id}' -t "$load" -h -l 75% -c "$repo" "$(pane relay \
    "$bin/udepe listen 9999 --bind 127.0.0.1 --forward 127.0.0.1 19000 --output none \
--log-level debug --stats-interval 2 --idle-timeout 5 --unanswered-timeout 2")")
echo_p=$(tmux split-window -d -P -F '#{pane_id}' -t "$relay" -h -l 45% -c "$repo" \
    "$(pane echo "$bin/udepe-bench echo 19000")")
sockets=$(tmux split-window -d -P -F '#{pane_id}' -t "$echo_p" -v -l 80% -c "$repo" \
    "$(pane sockets "watch -t -n1 \"ss -uanp | grep 'udepe\\\"' | sort -k4\"")")

tmux select-pane -t "$relay" -T 'RELAY PATH  relay :9999 <-> upstream :19000 (sessions, stats every 2s)'
tmux select-pane -t "$echo_p" -T 'RELAY PATH  upstream: udepe-bench echo :19000'
tmux select-pane -t "$sockets" -T 'RELAY PATH  relay sockets: one per session -> :19000'
tmux select-pane -t "$load" -T 'RELAY PATH  client: udepe-bench load -> :9999'
tmux select-pane -t "$listener" -T 'DIRECT PATH  listener :9998'
tmux select-pane -t "$sender" -T 'DIRECT PATH  sender: udepe send -> :9998'
tmux set -w -t "$w" pane-border-status top
tmux set -w -t "$w" pane-border-format ' #{pane_title} '
tmux set -w -t "$w" allow-rename off
tmux set -p -t "$relay" allow-set-title off 2>/dev/null || true
tmux select-pane -t "$relay"
tmux select-window -t "$w"
