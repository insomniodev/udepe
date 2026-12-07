# Operator guide

For whoever runs `udepe listen --forward` as a service. `udepe listen --help` has the
syntax of every option named here, and [decisions.md](decisions.md) has the
reasons behind the behaviour and what is still provisional.

## Install

[`dist/release.sh`](../dist/release.sh) builds the artifacts of a commit and
lists them in its header. On the target host:

```bash
sha256sum -c SHA256SUMS
install -m 0755 udepe /usr/local/bin/udepe
udepe --version
```

Keep `udepe.debug` with the release: it turns the addresses of a crash into
source lines.

## Run as a service

[`dist/udepe.service`](../dist/udepe.service) is a systemd unit that runs the
relay as an unprivileged, sandboxed service. Its comments say what each
exception to the sandbox is for. What has to be decided for a deployment is
its `ExecStart` line:

| Decide | Guidance |
| --- | --- |
| Listening address | Without one the relay listens on every address of the host, IPv4 and IPv6. Give the one address clients are meant to use. |
| Who may use it | Anyone who can reach the port can open sessions and reach the upstream through the relay. `--allow` limits that to the given networks; a firewall in front does the same earlier. Source addresses can be forged, so this keeps strangers out and proves nothing about who sends. |
| Upstream | An IP literal. A name is resolved once, at start, and a relay whose name does not resolve does not start. `--ipv4` or `--ipv6` picks the family when a name has both. |
| Output | `--output none`. A service has no reader for payload lines. |
| Sessions | `--max-sessions` is the number of clients served at once; the unit's `LimitNOFILE` must be that plus 64. The ephemeral port range must be larger still, see [Kernel settings](#kernel-settings). |
| One source's share | `--source-sessions` and `--source-open-rate` bound what one IPv4 address or one IPv6 /64 can take of the session table. Clients behind one NAT address share that bound. |
| Timeouts | `--idle-timeout` must exceed the longest silence of a healthy client; `--unanswered-timeout` the longest time the upstream takes to send its first reply. |
| Buffers | `--recv-buffer` if the kernel's `RcvbufErrors` grows under load, `--send-buffer` if `return_dropped` does. Both size the listening socket, and the relay logs what the kernel granted. Datagrams to the upstream leave from one socket per session, each with the system's default send buffer. |
| Counters | `--stats-interval 60`, or `SIGUSR1` from whatever collects them. |

A restart closes every session. Clients keep working if their protocol
tolerates a new source port on the upstream side; the upstream sees each of
them as a new peer.

## Kernel settings

| Setting | Why it matters |
| --- | --- |
| `net.core.rmem_max`, `net.core.wmem_max` | Caps on `--recv-buffer` and `--send-buffer`. A request above the cap is granted the cap. |
| `net.core.wmem_default` | The send buffer of each session's socket towards the upstream. |
| `net.ipv4.ip_local_port_range`, `net.ipv4.ip_local_reserved_ports` | Each session holds one ephemeral port, shared with every other program on the host. The relay refuses to start with a `--max-sessions` the range cannot hold. |
| `net.netfilter.nf_conntrack_max`, `nf_conntrack_udp_timeout` | Only where connection tracking is loaded: every session is a tracked flow on each side of the relay. A full table drops datagrams before the relay sees them, and a timeout shorter than `--idle-timeout` forgets a flow the relay still holds. |

Drops in the kernel are invisible to the relay. Watch `RcvbufErrors`,
`SndbufErrors` and `InErrors` on the `Udp:` lines of `/proc/net/snmp`
alongside the relay's own counters.

## What the relay reports

Everything goes to stderr, one line each, as `<level>: <message>`.
`--log-level` sets the least severe level written. Warnings about failing
datagrams are limited to one per second for each kind of failure, with a count
of those left out, and stderr never holds the relay up: when its reader is
slower than the relay, lines are discarded and counted.

A stats line is `stats:` followed by `name=value` pairs. It is written every
`--stats-interval`, on `SIGUSR1`, and once more when the relay stops. Values
count from the start of the process unless the table says otherwise. The
thresholds are starting points until the first deployment has set its own.

| Counter | Meaning | Act when |
| --- | --- | --- |
| `client_datagrams`, `client_bytes` | Received from clients. | The rate leaves the expected band. |
| `forwarded_datagrams`, `forwarded_bytes` | Sent on to the upstream. | It falls behind `client_datagrams`: one of the counters below says why. |
| `reply_datagrams`, `reply_bytes` | Received from the upstream. | |
| `returned_datagrams`, `returned_bytes` | Sent back to clients. | It falls behind `reply_datagrams`. |
| `forward_dropped`, `return_dropped` | Not sent: the send buffer was full. | More than 0.1% of the traffic in that direction over five minutes. Towards clients, raise `--send-buffer`; towards the upstream, a single session is sending faster than its link takes. |
| `forward_refused`, `upstream_refusals` | The upstream host answered that nothing listens on its port. | Growing for more than a minute: the upstream is down. |
| `forward_unreachable`, `return_unreachable` | No route to the peer. | Any growth: routing or an interface is down. |
| `forward_oversized`, `return_oversized` | Larger than the outgoing interface carries; the relay does not fragment. | Any growth: a peer sends datagrams larger than the path's MTU. |
| `return_refused` | A client's host answered that the client is gone. | Informational. |
| `forward_other`, `return_other`, `receive_errors` | Failures of no named kind; the warning carries the system's message. | Any sustained growth. |
| `sessions` | Open now. | Above 80% of `--max-sessions`. |
| `sessions_peak` | The most open at once. | Use it to size `--max-sessions`, which has to be at least 1. |
| `sessions_opened`, `sessions_expired` | Opened; closed for being idle. | Opening far faster than clients arrive: a scan or a flood of forged sources. |
| `sessions_refused` | Datagrams of new senders dropped because the table was full. | Any growth: raise `--max-sessions`, or find who fills the table. |
| `sessions_limited` | Datagrams of new senders dropped by `--source-sessions` or `--source-open-rate`. | Growth from sources that are meant to be served. |
| `denied_datagrams` | Datagrams from outside `--allow`. | Informational: this is the allow-list working. |
| `sessions_failed` | Datagrams dropped because a session could not get a socket. | Any: the process is out of descriptors or the host out of ports. |
| `sessions_aborted` | Sessions closed because their socket failed. | Any sustained growth. |
| `send_segments` | Datagrams one send call carries now; 1 means no segmentation offload. | It is 1 without `--no-offload`: the kernel or the interface refused offload, and throughput is lower. |
| `longest_turn_us` | The longest the loop took over one round of work, in microseconds, since the previous stats line. | Above 10,000 repeatedly: the relay is overloaded or starved of CPU. |
| `diagnostics_discarded` | Lines not written to stderr: its reader was too slow, or writing failed. | Any: log lines are missing. |

## Signals and exit status

| Signal | Effect |
| --- | --- |
| `SIGUSR1` | Writes a stats line. |
| `SIGTERM`, `SIGINT` | Stops as described under [Shutdown](decisions.md#shutdown). |

| Exit status | Meaning |
| --- | --- |
| 0 | Stopped by a signal. |
| 1 | Could not start, or a failure the relay cannot continue after: the last `error:` line says which. The unit restarts it. |
| 2 | Invalid command line. The unit does not restart it. |
| Killed by `SIGABRT` | A bug. A line on stderr starting with `panic:` names the source location; report it with the output of `udepe --version`. The unit restarts it. |

A failing datagram never stops the relay. What does: the listening socket or
the event loop failing for good, and a payload line that cannot be written
when output is not `none`.

## First rollout

Start one instance beside the path it will replace and move a share of the
clients to it. Before moving more, a day of traffic should show:

* `forwarded_datagrams` and `returned_datagrams` keeping pace with
  `client_datagrams` and `reply_datagrams`;
* `sessions_peak` below 80% of `--max-sessions`;
* no growth of `sessions_failed`, `sessions_aborted`, `receive_errors`,
  `diagnostics_discarded` or the kernel's `RcvbufErrors`;
* memory and open descriptors returning to the same level after each busy
  period.

Roll back when clients report lost or misdirected replies, when the relay
restarts by itself, or when one of the four points above stops holding and
its counter's remedy does not fix it. Rolling back is pointing clients at the
previous path: the relay holds no state that has to be moved.
