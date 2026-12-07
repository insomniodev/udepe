# Baseline

What `udepe` does on one core before any work on its I/O path, measured with
the tools in this repository. Later changes are compared against these
numbers on the same host with the same command.

## Method

```bash
bench/baseline.sh > results.txt
```

The script pins `udepe` to one core and the measuring tools,
[`udepe-bench load` and `udepe-bench echo`](../tools/udepe-bench), to another. Every
payload carries a client id, a sequence number and a send time, so loss,
duplication, reordering, misrouted replies and latency are read from the
replies rather than inferred from totals. The generator sends on a fixed
schedule whether or not replies arrive.

For each scenario it reports:

* **Loss onset**: the highest offered rate, found to within about 5%, at which
  no more than 0.1% of datagrams are lost over 5 seconds.
* **At the reference rate** of 10,000 datagrams per second for 20 seconds, three
  times: latency of the round trip through the relay, CPU time of the process
  as a share of one core, resident memory, open descriptors, and the kernel's
  own UDP drop counters (`InErrors`, `RcvbufErrors`, `SndbufErrors` in
  `/proc/net/snmp`), which the application never sees.

A plain listener sends nothing back, so its loss is the kernel's receive
errors and it has no latency.

## Host

A 2-core virtual machine (DO-Premium-Intel, 5 GB) running Linux 6.8.0-155 in a
container, rustc 1.99.1, commit `72e8cbb`, 6 December 2026. All traffic is on
loopback.

| Setting | Value |
| --- | --- |
| Descriptor limit | 1,048,576 |
| Ephemeral port range | 32768 to 60999, none reserved |
| Connection tracking | loaded |
| Socket buffer limits (`net.core.rmem_*`, `wmem_*`) | not readable in this container |

This is a provisional reference host: the system under test, the generator and
the echo upstream share two cores, and the hypervisor's scheduling shows up as
latency spikes of tens of milliseconds. Performance numbers for a release need
two real hosts.

## Results

100 clients, 200-byte payloads unless noted. Figures at the reference rate are
the median of three runs; the range is given where the runs disagree.

| Scenario | Loss onset (datagrams/s) | CPU | p50 | p99 | Lost | Memory |
| --- | --- | --- | --- | --- | --- | --- |
| Tools alone: generator to echo | 38,000 | 13% | 31 µs | 160 µs | 0 | 1.9 MB |
| Listen, stdout to `/dev/null` | 36,400 | 13% | | | 0 | 2.2 MB |
| Listen, stdout to a pipe | 30,100 | 17% | | | 0 | 2.1 MB |
| Relay, stdout to `/dev/null` | 20,000 | 50% | 96 µs | 343 µs (310 to 2,187) | 0 | 2.4 MB |
| Relay, stdout to a pipe | 26,900 | 57% | 120 µs | 3.7 ms (1.7 to 6.6) | 0 to 0.06% | 2.4 MB |
| Relay, 1,200-byte payloads | 16,900 | 51% | 110 µs | 6.7 ms (0.4 to 12) | 0.04% to 0.2% | 2.4 MB |
| Relay, each client replaced every 5 s | 38,000 | 50% | 94 µs | 425 µs (329 to 1,249) | 0.02% | 2.7 MB |

No reply was misrouted, duplicated, reordered or corrupted in any run. Every
lost datagram was counted by the kernel as a receive-buffer overflow; none was
dropped by the application.

A relay holds one descriptor per session. Sessions from earlier runs stay open
for the 60-second idle timeout, so the count during a run was between 400 and
1,000, and up to 1,870 with clients being replaced.

## Reading the numbers

* The tools alone lose datagrams at 38,000 per second, so no scenario can show
  a higher onset, and the relay's onset (17,000 to 38,000 across scenarios that
  should differ little) is within the noise of this host. It is not a usable
  regression signal here.
* CPU and median latency at the reference rate repeat to within about 5% and
  8%. They are the comparison to use on this host: the relay costs about 50 µs
  of CPU per round trip, a plain listener about 13 µs per datagram.
* Writing to a pipe instead of `/dev/null` adds about 4 points of CPU to the
  listener and 7 to the relay.
* Loss starts when a scheduling stall of a few milliseconds overflows the
  default receive buffer, which is why it comes in bursts and why the tail
  latency varies between runs.

## Qualification

Commit `6965773`, same host, 6 December 2026. The host was shared with
unrelated work during these runs, so absolute latency is worse than in the
table above; the comparison is between binaries run in turn within one
session.

### Against the baseline

The relay scenario at the reference rate, stdout to `/dev/null`, six rounds
that alternate the two binaries. Medians:

| Compared with | CPU | p50 | p90 | p99 | Runs with loss |
| --- | --- | --- | --- | --- | --- |
| `72e8cbb`, the baseline | 47% to 50.5% | 120 to 114 µs | 1.16 to 1.10 ms | 4.9 to 6.4 ms | 2 to 3 of 6 |
| `304a6dd`, after the split into crates | 49.5% to 51% | 109 to 106 µs | 450 to 435 µs | 4.4 to 5.1 ms | 3 to 2 of 6 |

CPU is up by 3 to 7% and the median is unchanged, both inside the 10% this
host can resolve. p90, p99 and loss vary tenfold between rounds of the same
binary and follow the generator's own scheduling lag, so they say nothing
about either binary. Loss onset was not measured again, for the reason given
under [Reading the numbers](#reading-the-numbers).

### Soak

```bash
bench/soak.sh > soak.txt
```

One hour at 5,000 datagrams per second from 200 clients, each replaced every
10 seconds, with the upstream away for 20 seconds in the middle. Commit
`f687adf`; the relay code did not change on the datagram path after it.

| Check | Result |
| --- | --- |
| Replies misrouted, corrupted, duplicated or reordered | 0 of 17.9 million |
| Dropped by the relay (`forward_dropped`, `return_dropped`, `receive_errors`) | 0 |
| Memory | 2.9 MB at the start, 3.0 MB from minute 19 to the end |
| Descriptors | 296 to 306 under load, 8 after it, as before it |
| Sessions | 83,485 opened, all expired, at most 497 at once, 0 at the end |
| Upstream away | 100,029 datagrams lost, 100,028 counted in `upstream_refusals`; 4 lost in the minute after |
| Lost otherwise | 0.19%, never by the relay: see below |

Of 18,000,000 datagrams sent the relay read 17,970,670 and forwarded every
one; the rest overflowed its receive buffer while the process was not
scheduled, for up to 226 ms at a time (`longest_turn_us`). The remaining loss
was at the receive buffers of the upstream and of the clients. With the host
this busy the latency figures of the soak mean nothing and are not recorded.

### Not yet run

These need what this host does not have, and their first run is still to
come:

* [`ci/netns.sh`](../ci/netns.sh) and [`ci/service.sh`](../ci/service.sh),
  which need root.
* The [CI workflow](../.github/workflows/ci.yml).
* Any measurement on two hosts, which is what settles tail latency and loss
  onset.
