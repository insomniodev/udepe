# udepe

Minimal UDP sender, listener and session-tracking relay. Rust 1.99, edition 2024.

```bash
cargo run -- listen 9998 --bind 127.0.0.1
cargo run -- send 127.0.0.1 9998 "hello"

# relay to another listener; replies are routed back to each sender
cargo run -- listen 9999 --forward 127.0.0.1 9998

cargo test --workspace
ci/check.sh   # everything CI checks
```

Received datagrams go to stdout as `<from>: <data>`; status goes to stderr.
`udepe listen --help` lists the options: output format, limits on sessions and on
who may open them, timeouts, socket buffers and counters.

## Benchmark tool

Build with `cargo build -p udepe-bench`. Start the echo server in one terminal
and run the load generator in another.

```bash
target/debug/udepe-bench echo 9001 --bind 127.0.0.1
target/debug/udepe-bench load 127.0.0.1 9001 --rate 100
```

`udepe-bench echo` defaults to loopback. `udepe listen` defaults to all
interfaces. Each command accepts `--help`. Existing scripts can still use
`udepe-echo`, `udepe-load`, and a positional bind address after the port.

## Dashboard

`udepe-tui` runs one local relay trial from a terminal screen: Enter starts
`udepe-bench echo`, then `udepe listen --forward` in front of it, then
`udepe-bench load` against the relay. Each waits until the one before says
where it listens; all bind free ports on 127.0.0.1. Rate, clients and duration
can be edited between runs.

```bash
cargo build --workspace
target/debug/udepe-tui
```

The screen shows the endpoints in use, the datagrams counted each way, and
loss, p99 and errors together. Tab switches between the programs' output, the
command lines they were started with, and the raw report and stats lines.
When the load ends, fails or is stopped with Esc, and when the dashboard
quits, every program it started is stopped. `udepe-tui --help` lists the
keys. The programs are looked up beside `udepe-tui`, then on the search path;
`--bin-dir` names another directory. `udepe` and `udepe-bench` still run on
their own, as above.

## Layout

| Path                     | Role                                                          |
| ------------------------ | ------------------------------------------------------------- |
| `src/main.rs`            | Binary boundary: args, logger, address resolution, exit codes |
| `src/cli.rs`             | Pure, zero-copy argument parsing                              |
| `src/output.rs`          | How a datagram is shown on stdout                             |
| `src/listen.rs`          | The listen command: receive, print, optionally relay          |
| `src/diagnostics.rs`     | Status lines on stderr that never wait for their reader       |
| `src/stats.rs`           | The line of counters and when it is written                   |
| `src/control.rs`         | Requests from signals to the listen loop: stop, report        |
| `src/limits.rs`          | How many sessions the host has room for                       |
| `crates/udepe-transport` | Library: socket policy, batched I/O and the event loop        |
| `crates/udepe-relay`     | Library: session table and relay loop                         |
| `tools/udepe-bench`      | Load generator and echo upstream for measurements             |
| `tools/udepe-tui`        | Terminal dashboard for a local echo, relay and load trial     |
| `examples/consumer`      | An outside project using the two libraries                    |
| `tests/`                 | End-to-end tests against the built binary                     |
| `bench/`                 | Baseline measurement, soak and tmux demo scripts              |
| `ci/`                    | The checks CI runs, and qualification on real links           |
| `dist/`                  | Service unit and release build script                         |

Code that used the modules this replaced is covered in
[docs/migration.md](docs/migration.md).

## I/O model

No async runtime. The transport's `Reactor` is a single-threaded event loop on
`mio` (epoll on Linux); `quinn-udp` batches the system calls underneath
(`recvmmsg`, GRO on receive, GSO on send). Neither appears in the libraries'
public API, which `ci/public-api.sh` checks. Sessions are rows in a table owned
by the loop, so nothing is locked or shared between threads.

Datagrams are never fragmented: one larger than the path MTU is dropped.
When a send buffer is full, datagrams are dropped rather than queued.

## Features

`forward` (default) enables `listen --forward` and pulls in `udepe-relay`.
Build without it using `cargo build --no-default-features`.

## Running a relay

[docs/operator-guide.md](docs/operator-guide.md) covers installing a release,
the service unit, kernel settings, what the counters mean and when to act on
them.

## Measurements and decisions

[docs/baseline.md](docs/baseline.md) records what the relay does on one core
and how that was measured. [docs/decisions.md](docs/decisions.md) records the
choices that shape the code and what would change them.
