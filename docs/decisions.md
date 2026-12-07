# Decisions

Choices that shape the code, with what would change them. **Provisional** means
adopted so work can proceed and still to be confirmed with the first consumer;
**open** means nothing depends on it yet and no choice has been made.

## Scope of the first release

Provisional.

* One event loop per process. If one core cannot carry the consumer's load,
  this is revisited before release; per-core `SO_REUSEPORT` sockets would then
  need session affinity that survives workers joining and leaving.
* Payloads are opaque: no inspection, authentication or encryption.
* One upstream per relay: no balancing and no failover.
* Sessions live in memory. A restart closes them all; each client then gets a
  new session, and its upstream source port may change.
* A full send buffer drops datagrams, as the [readme](../readme.md#io-model)
  describes. Nothing is queued.
* Linux is the only platform: nothing else is built or tested.

## Embedding

Provisional: the library owns the event loop, and the caller starts it and
stops it. The session logic performs no I/O and takes the time as an argument,
so a variant driven by the caller's own loop or runtime can be added without
rewriting it.

Changes if the consumer must multiplex the relay's sockets with its own on one
thread.

## Distribution

Open: the license, and whether the libraries are published to a registry or
consumed as a git dependency. Until a license is chosen the packages stay
`publish = false`.

Provisional: the minimum Rust version is 1.99, the libraries share one version
number, and that number follows semantic versioning with 0.x allowing breaking
changes between minor versions.

## Option grammar

Provisional: the parser stays hand-written and has no configuration file.
Positional arguments come first and named options follow in any order. Every
command line accepted before named options existed keeps its meaning.

## Session limit

Provisional: a relay holds at most 4096 sessions unless told otherwise. A new
sender beyond that is dropped and counted, never queued, and existing
sessions are unaffected. A limit of zero is refused, on the command line and
when the host has room for no session at all.

Each session costs one descriptor and one ephemeral port. Before it starts,
the relay compares its limit with the process's limit on open files, keeping
64 descriptors free for everything else, and with the size of the ephemeral
port range without its reserved ports. A limit given on the command line that
does not fit is an error; the default is lowered to fit, with a warning. The
process does not raise its own limit: the service that runs it sets it. Ports
are shared with other processes, so a session can still fail to open; that is
counted and leaves the other sessions alone.

Changes with the consumer's number of concurrent clients.

## Session timeouts

Provisional: only a datagram from the client keeps its session open. A
session closes 60 seconds after the last one, or 10 seconds after it if the
upstream has not answered since the session opened. Replies do not count, so
an upstream that keeps sending cannot hold the session of a client that has
gone, and a sender that is never answered (a probe, or a forged source) gives
its slot back early. Both times are options of the relay.

A reply that arrives after its session closed is dropped by the kernel: the
session's socket is gone.

Changes with the consumer's idle periods and reply delays: a protocol whose
clients listen silently for longer than the idle timeout needs a longer one,
or replies that refresh.

## Datagram fidelity

Provisional:

* A reply leaves from the local address its client sent to, so a session is a
  client endpoint together with that address. A client that contacts two
  addresses of the host has two sessions.
* Datagrams are sent unfragmented by the relay and by `send` alike, as the
  [readme](../readme.md#io-model) describes. One too large for the outgoing
  interface is refused locally and counted; one too large for a later hop is
  lost without the sender being told.
* ECN marks are not carried across the relay: every datagram it sends is
  unmarked.

Changes if the consumer's protocol relies on fragmentation or on ECN.

## Output

Provisional: printing payloads is part of what `listen` does, with or without
a relay. It waits for a slow reader of its standard output and stops when that
output is closed. `--output none` is the mode for a relay nobody reads: it
writes nothing, so its standard output cannot hold it up or end it.

The default format stays the payload as received, which lets a payload span
lines; `--output escaped` is the format for anything that parses the lines.

Changes if a consumer needs payload lines from a relay that must not wait for
their reader.

## Shutdown

Provisional: on `SIGTERM` or `SIGINT`, `listen` finishes the turn of its loop
that is in progress, writes what it has received to its output, writes its
counters as a last stats line and exits with status 0. Datagrams still queued
in the kernel are lost, and so are the sessions: nothing is drained.

It has two seconds for that. A reader that does not take the output cannot
hold the exit up longer: the process then says so on stderr, takes at most
one more second to get its status lines out, and exits with status 0 all the
same, since it was asked to stop and did. The counters of the loop it gave up
on are not written in that case.

Signals are received through the `signal-hook` crate, on a thread of their
own that does nothing but set a flag and wake the loop. The crate was chosen
because it offers this without unsafe code in this repository, is the most
widely used one for it, and brings one dependency of its own besides `libc`.
Updates to it are reviewed like updates to the socket dependencies.

Changes if the consumer's supervisor needs a longer or a configurable limit.

## Threat model

Provisional assumptions:

* Anyone on the network the listening port is bound to can send to it, and can
  forge the source address of what they send.
* The upstream and the host are trusted.
* A reply is whatever arrives from the upstream's address on a session's
  socket. The relay cannot tell a reply to the current session from a late
  reply to an earlier session that held the same local port.

Controls, each with what it does not cover:

| Threat | Control | Left open |
| --- | --- | --- |
| A stranger uses the relay to reach the upstream | `--allow` drops datagrams from outside the given networks before anything else is done with them | A forged source inside an allowed network passes; only the network in front can stop that |
| Forged sources fill the session table | The [session limit](#session-limit), and the short timeout for sessions the upstream has not answered | Until they expire, forged sessions take slots that real clients cannot get |
| One source takes every slot | `--source-sessions` and `--source-open-rate` bound an IPv4 address or an IPv6 /64 | Clients behind one address share its bound; a sender that owns many addresses is bounded only by the session limit |
| The upstream is flooded through the relay | None in the relay: it forwards what an admitted session sends | Rate limits per session belong to the upstream or to a firewall |
| The relay amplifies | It sends one datagram for each one it receives and never answers by itself | An upstream that answers small requests with large replies is amplified through the relay as it would be directly |
| A flood of log lines or a stalled reader stops the relay | Warnings are limited to one per second and kind, status lines never wait for their reader, and `--output none` writes no payloads | With payload output on, a reader that stops reading stops the relay |
| Malformed input crashes the process | Payloads are never parsed; code that handles datagrams is checked for constructs that can panic, and a panic ends the process for its supervisor to restart | Bugs in dependencies and in the kernel interface |
| The process is taken over | The [service unit](../dist/udepe.service) runs it without privileges, capabilities or write access | Whatever the unit's sandbox does not cover |

Provisional: no network is denied and no source is bounded unless the
command line says so, because the right values are the deployment's. A source
is an IPv4 address or an IPv6 /64: what a sender cannot vary for free. Only
the relay has these controls; a listener that does not relay prints what it
receives from anyone.

Open, and needed before isolation between sessions is promised: which networks
reach the port in the first deployment, the admission controls it requires,
the longest time the upstream takes to reply, and whether late replies after
port reuse are acceptable or need a marker in the consumer's protocol.

## Performance limits

Open: the consumer's required rate, latency and resource limits.

Provisional: no change may raise the relay's CPU share or median latency at
the reference rate by more than 10% against the numbers in
[baseline.md](baseline.md), measured on the same host with the same command.
That document explains why loss onset and tail latency cannot be compared on
the current reference host.
