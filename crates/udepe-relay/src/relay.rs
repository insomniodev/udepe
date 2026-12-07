//! The relay loop: a [`Reactor`] with one listening socket for clients and
//! one connected socket per session for the upstream, driven by a
//! [`Sessions`] table. This is where the table meets I/O: sockets are opened
//! and closed as sessions open and close, the clock is read, and session
//! events are logged: openings and closings at debug level, failures as
//! warnings, each kind at most once per second.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use log::{debug, warn};
use udepe_transport::{ErrorKind, Reactor, Received, RecvBatch, SocketId, Waker, canonical};

use crate::counters::Snapshot;
use crate::error::Error;
use crate::prefix::Prefix;
use crate::sessions::{Flow, Limits, Refusal, Route, Sessions, Slot};
use crate::throttle::Warnings;

/// What a [`Relay`] relays to, the bounds on its sessions, and how its
/// listening socket is set up.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct Config {
    /// Where every client's datagrams go.
    pub upstream: SocketAddr,
    /// Bounds on the sessions.
    pub limits: Limits,
    /// Bytes of receive buffer to ask the kernel for on the listening
    /// socket; `None` leaves the system default. What was granted is in
    /// [`Relay::buffers`].
    pub recv_buffer: Option<usize>,
    /// Bytes of send buffer to ask for on the listening socket, as
    /// `recv_buffer`.
    pub send_buffer: Option<usize>,
    /// Whether sends use segmentation offload where the platform has it;
    /// without, every datagram takes a system call of its own.
    pub offload: bool,
    /// The sources served: a datagram whose sender no prefix contains is
    /// dropped before anything else happens to it, see
    /// [`Snapshot::denied_datagrams`]. Empty serves every source.
    pub allow: Vec<Prefix>,
}

impl Config {
    /// A relay to `upstream` with the default [`Limits`], system default
    /// buffers, offload on, and every source served.
    #[must_use]
    pub fn new(upstream: SocketAddr) -> Self {
        Self {
            upstream,
            limits: Limits::default(),
            recv_buffer: None,
            send_buffer: None,
            offload: true,
            allow: Vec::new(),
        }
    }
}

/// The buffer sizes the kernel granted the listening socket, for each size
/// the [`Config`] asked for; `None` where nothing was asked.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Buffers {
    /// Bytes of receive buffer. Linux grants twice the request, for its own
    /// bookkeeping, up to a system limit.
    pub recv: Option<usize>,
    /// Bytes of send buffer, granted as `recv`.
    pub send: Option<usize>,
}

/// A relay bound to a local address: forwards each datagram to one upstream through a per-client
/// socket and routes replies back through the listening socket, so clients see replies coming
/// from the address they sent to.
///
/// A session belongs to a [`Flow`]: a client, and the local address it sent
/// to where the platform reports it. Replies leave from that address, also
/// when the listening socket is bound to a wildcard address on a host with
/// several.
///
/// Single-threaded state: nothing blocks except the wait in [`Relay::turn`],
/// and other threads reach it only through a [`Handle`].
pub struct Relay {
    reactor: Reactor,
    /// The listening socket: clients send to it and replies leave from it.
    front: SocketId,
    sessions: Sessions,
    upstream: Upstream,
    /// Receive buffers, reused for both directions.
    batch: RecvBatch,
    buffers: Buffers,
    /// [`Config::allow`].
    allow: Box<[Prefix]>,
    counters: Snapshot,
    warnings: Warnings,
    /// Set for good by [`Handle::stop`].
    stop: Arc<AtomicBool>,
}

/// Stops or wakes a [`Relay`] from any thread. Neither call blocks, and both
/// may be made any number of times, before or during a turn.
#[derive(Debug, Clone)]
pub struct Handle {
    stop: Arc<AtomicBool>,
    waker: Waker,
}

impl Handle {
    /// Stops the relay for good. The turn in progress finishes what the
    /// reactor's receive budget allows and returns; every later
    /// [`Relay::turn`] returns at once without waiting, reading or expiring,
    /// and [`Relay::run`] returns. The sockets stay open until the relay is
    /// dropped.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.waker.wake();
    }

    /// Makes the relay's current turn, or else its next one, return promptly
    /// without stopping anything, for a caller that wants to do something
    /// between turns, such as taking a snapshot.
    pub fn wake(&self) {
        self.waker.wake();
    }
}

/// The upstream side of the sessions: one connected socket per session.
struct Upstream {
    addr: SocketAddr,
    /// Socket of each session, by slot index.
    sockets: Vec<Option<SocketId>>,
    /// Session of each socket, for readiness events.
    slots: HashMap<SocketId, Slot>,
}

impl Relay {
    /// Binds the listening socket on `local` (an IPv6 address also accepts
    /// IPv4 traffic) for a relay as `config` describes.
    ///
    /// # Errors
    ///
    /// Fails if the event loop cannot be set up, the socket cannot be bound,
    /// or the kernel rejects a buffer size.
    pub fn bind(local: SocketAddr, config: Config) -> Result<Self, Error> {
        let Config {
            upstream,
            limits,
            recv_buffer,
            send_buffer,
            offload,
            allow,
        } = config;
        let mut reactor = if offload {
            Reactor::new()?
        } else {
            Reactor::without_offload()?
        };
        let front = reactor.bind(local)?;
        let buffers = Buffers {
            recv: recv_buffer
                .map(|bytes| reactor.set_recv_buffer(front, bytes))
                .transpose()?,
            send: send_buffer
                .map(|bytes| reactor.set_send_buffer(front, bytes))
                .transpose()?,
        };
        Ok(Self {
            reactor,
            front,
            sessions: Sessions::new(limits, Instant::now()),
            upstream: Upstream {
                addr: upstream,
                sockets: Vec::new(),
                slots: HashMap::new(),
            },
            batch: RecvBatch::new(),
            buffers,
            allow: allow.into_boxed_slice(),
            counters: Snapshot::default(),
            warnings: Warnings::default(),
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Returns the address the listening socket is bound to, useful when
    /// binding port 0.
    ///
    /// # Errors
    ///
    /// Fails if the OS cannot report the address.
    pub fn local_addr(&self) -> Result<SocketAddr, Error> {
        Ok(self.reactor.local_addr(self.front)?)
    }

    /// Returns the buffer sizes the kernel granted the listening socket.
    #[must_use]
    pub fn buffers(&self) -> Buffers {
        self.buffers
    }

    /// Returns a handle that stops or wakes this relay from any thread.
    #[must_use]
    pub fn handle(&self) -> Handle {
        Handle {
            stop: Arc::clone(&self.stop),
            waker: self.reactor.waker(),
        }
    }

    /// Returns whether [`Handle::stop`] has been called.
    #[must_use]
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Returns the number of open sessions.
    #[must_use]
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Returns the relay's counters, and starts measuring
    /// [`Snapshot::longest_turn`] afresh.
    pub fn snapshot(&mut self) -> Snapshot {
        let mut snapshot = self.counters;
        snapshot.sessions = u64::try_from(self.sessions.len()).unwrap_or(u64::MAX);
        let segments = self
            .reactor
            .offload(self.front)
            .map_or(0, |o| o.send_segments);
        snapshot.send_segments = u64::try_from(segments).unwrap_or(u64::MAX);
        self.counters.longest_turn = Duration::ZERO;
        snapshot
    }

    /// Runs the loop once: waits at most `timeout` (and never past the next expiry sweep), relays
    /// what arrived, expires idle sessions. `observe` sees every buffer received from a client
    /// before it is forwarded; its error ends the turn and is returned.
    ///
    /// A buffer may hold several datagrams of one sender, see
    /// [`Received::datagrams`]. A failed forward is logged and the turn goes
    /// on. A datagram from a new client while the sessions are at
    /// [`Limits::max_sessions`] is still shown to `observe`, then dropped and
    /// counted in [`Snapshot::sessions_refused`]; one whose source is at
    /// [`Limits::source_sessions`] or [`Limits::source_open_rate`] likewise,
    /// but counted in [`Snapshot::sessions_limited`] and logged as a warning
    /// naming the client and the limit. A datagram from a source
    /// that [`Config::allow`] does not serve is counted in
    /// [`Snapshot::denied_datagrams`] and dropped before anything else: the
    /// observer does not see it, it opens or refreshes no session, and
    /// nothing is logged about it. The turn may return early
    /// without having relayed anything, so call it in a loop; it returns
    /// early when woken through a [`Handle`], and at once, doing nothing, once
    /// the relay is [stopped](Handle::stop).
    ///
    /// Each ready socket is read until it is empty or has used up the
    /// reactor's receive budget for the turn
    /// ([`RECV_BUDGET`](udepe_transport::RECV_BUDGET)); what is left is read
    /// in the next turn, which then does not wait. A receive error that is
    /// not fatal is counted in [`Snapshot::receive_errors`], logged and
    /// skipped: the socket is read again in the next turn. A fatal one on a
    /// session socket closes that session, see
    /// [`Snapshot::sessions_aborted`].
    ///
    /// # Errors
    ///
    /// Fails if waiting fails, if receiving on the listening socket fails
    /// with [`ErrorKind::Fatal`], or with [`Error::Observer`] if `observe`
    /// fails. Either way the relay stays usable, and the next turn reads what
    /// this one left unread.
    pub fn turn(
        &mut self,
        timeout: Option<Duration>,
        observe: &mut dyn FnMut(Received<'_>) -> io::Result<()>,
    ) -> Result<(), Error> {
        if self.stopped() {
            return Ok(());
        }
        let sweep = if self.sessions.is_empty() {
            None
        } else {
            self.sessions.next_deadline(Instant::now())
        };
        let timeout = match (timeout, sweep) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.reactor.poll(timeout)?;
        // One clock read per turn after polling, not one per datagram.
        let now = Instant::now();
        let worked = self.work(now, observe);
        self.counters.turn(now.elapsed());
        worked
    }

    /// Calls `turn` until the relay is [stopped](Handle::stop).
    ///
    /// # Errors
    ///
    /// Returns the first error of [`Relay::turn`].
    pub fn run(
        &mut self,
        observe: &mut dyn FnMut(Received<'_>) -> io::Result<()>,
    ) -> Result<(), Error> {
        while !self.stopped() {
            self.turn(None, observe)?;
        }
        Ok(())
    }

    /// Reads every socket the last poll reported, then expires idle
    /// sessions.
    fn work(
        &mut self,
        now: Instant,
        observe: &mut dyn FnMut(Received<'_>) -> io::Result<()>,
    ) -> Result<(), Error> {
        while let Some(id) = self.reactor.next_ready() {
            if id == self.front {
                self.receive(now, observe)?;
            } else if let Some(&slot) = self.upstream.slots.get(&id) {
                self.relay_replies(id, slot, now);
            }
        }

        let (reactor, upstream) = (&mut self.reactor, &mut self.upstream);
        let counters = &mut self.counters;
        self.sessions.expire(now, |slot, flow| {
            upstream.close(reactor, slot);
            counters.sessions_expired += 1;
            debug!("session {} closed", canonical(flow.client));
        });
        Ok(())
    }

    /// Reads the listening socket until it is empty or out of budget,
    /// showing each buffer to `observe` and then forwarding it upstream.
    fn receive(
        &mut self,
        now: Instant,
        observe: &mut dyn FnMut(Received<'_>) -> io::Result<()>,
    ) -> Result<(), Error> {
        loop {
            match self.reactor.recv(self.front, &mut self.batch) {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(err) => {
                    self.counters.receive_errors += 1;
                    if after_error(Side::Front, err.kind()) == AfterError::Fail {
                        return Err(err.into());
                    }
                    if let Some(more) = self.warnings.receive_front.admit(now) {
                        warn!("receiving failed: {err}{more}");
                    }
                    return Ok(());
                }
            }
            for received in self.batch.iter() {
                if !serves(&self.allow, received.from.ip()) {
                    self.counters.denied(received.data.len(), received.stride);
                    continue;
                }
                observe(received).map_err(Error::Observer)?;
                let forwarded = forward(
                    &mut self.reactor,
                    &mut self.sessions,
                    &mut self.upstream,
                    &mut self.counters,
                    received,
                    now,
                );
                let client = canonical(received.from);
                match forwarded {
                    Ok(Some(refusal)) => {
                        if let Some(limit) = source_limit(refusal)
                            && let Some(more) = self.warnings.limited.admit(now)
                        {
                            warn!("session for {client} refused: {limit}{more}");
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if let Some(more) = self.warnings.forward.admit(now) {
                            warn!("forwarding from {client} failed: {err}{more}");
                        }
                    }
                }
            }
        }
    }

    /// Reads the socket `id` of the session in `slot` until it is empty or
    /// out of budget, sending each reply to its client through the listening
    /// socket.
    fn relay_replies(&mut self, id: SocketId, slot: Slot, now: Instant) {
        let Some(flow) = self.sessions.flow(slot) else {
            return;
        };
        let client = flow.client;
        loop {
            match self.reactor.recv(id, &mut self.batch) {
                Ok(true) => {}
                Ok(false) => break,
                Err(err) => {
                    let next = after_error(Side::Session, err.kind());
                    if next == AfterError::Refusal {
                        self.counters.upstream_refusals += 1;
                        if let Some(more) = self.warnings.unreachable.admit(now) {
                            warn!("session {}: upstream unreachable{more}", canonical(client));
                        }
                        continue;
                    }
                    self.counters.receive_errors += 1;
                    if let Some(more) = self.warnings.receive.admit(now) {
                        warn!("session {}: receive failed: {err}{more}", canonical(client));
                    }
                    if next == AfterError::Close {
                        self.upstream.close(&mut self.reactor, slot);
                        self.sessions.abort(slot);
                        self.counters.sessions_aborted += 1;
                        debug!("session {} closed", canonical(client));
                    }
                    break;
                }
            }
            for reply in self.batch.iter() {
                self.sessions.reply(slot);
                self.counters.reply(reply.data.len(), reply.stride);
                let (data, stride) = (reply.data, reply.stride);
                let sent = match flow.local {
                    Some(local) => self
                        .reactor
                        .send_from(self.front, local, client, data, stride),
                    None => self.reactor.send(self.front, client, data, stride),
                };
                let failure = sent.as_ref().err().map(|err| (err.kind(), err.sent()));
                self.counters
                    .returned(reply.data.len(), reply.stride, failure);
                match sent {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::Dropped => {
                        debug!("session {}: reply dropped", canonical(client));
                    }
                    Err(err) => {
                        if let Some(more) = self.warnings.reply.admit(now) {
                            warn!("session {}: reply failed: {err}{more}", canonical(client));
                        }
                    }
                }
            }
        }
    }
}

/// Whether an allow-list serves a sender: an empty one serves everyone.
fn serves(allow: &[Prefix], sender: IpAddr) -> bool {
    allow.is_empty() || allow.iter().any(|prefix| prefix.contains(sender))
}

/// How a warning names the per-source limit behind `refusal`; None for a
/// refusal that is not logged.
fn source_limit(refusal: Refusal) -> Option<&'static str> {
    match refusal {
        Refusal::SourceSessions => Some("its source holds as many sessions as it may"),
        Refusal::SourceRate => Some("its source opens sessions too fast"),
        Refusal::Full => None,
    }
}

/// Which kind of socket a receive failed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    /// The listening socket.
    Front,
    /// A session's socket to the upstream.
    Session,
}

/// What the relay does after a failed receive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterError {
    /// An upstream refused an earlier datagram: count and log it as such,
    /// and keep reading the socket, whose queue may hold more.
    Refusal,
    /// Count and log it, and go on with the next ready socket; the reactor
    /// reports this one again.
    Skip,
    /// Count and log it, and close the session of the socket.
    Close,
    /// Count it and end the turn with it.
    Fail,
}

/// Decides what a receive error of `kind` on a socket of `side` leads to:
/// only a fatal error ends a turn or a session, and a kind added later is
/// treated as passing.
fn after_error(side: Side, kind: ErrorKind) -> AfterError {
    match (side, kind) {
        (Side::Front, ErrorKind::Fatal) => AfterError::Fail,
        (Side::Session, ErrorKind::Refused) => AfterError::Refusal,
        (Side::Session, ErrorKind::Fatal) => AfterError::Close,
        _ => AfterError::Skip,
    }
}

/// Sends `received` upstream through its sender's session, opening one if
/// needed, and counts it. A session whose socket cannot be opened is aborted;
/// a datagram the table has no room for is dropped and counted, and the
/// refusal returned for the caller to report.
fn forward(
    reactor: &mut Reactor,
    sessions: &mut Sessions,
    upstream: &mut Upstream,
    counters: &mut Snapshot,
    received: Received<'_>,
    now: Instant,
) -> Result<Option<Refusal>, udepe_transport::Error> {
    let (len, stride) = (received.data.len(), received.stride);
    let datagrams = counters.client(len, stride);
    let client = received.from;
    let flow = Flow {
        client,
        local: received.local,
    };
    let (slot, opened) = match sessions.route(flow, now) {
        Route::Existing(slot) => (slot, false),
        Route::Opened(slot) => (slot, true),
        Route::Refused(refusal) => {
            match refusal {
                Refusal::Full => counters.sessions_refused += datagrams,
                Refusal::SourceSessions | Refusal::SourceRate => {
                    counters.sessions_limited += datagrams;
                }
            }
            return Ok(Some(refusal));
        }
    };
    let id = match upstream.socket(slot) {
        Some(id) => id,
        None => match upstream.open(reactor, slot, client) {
            Ok(id) => {
                counters.opened(sessions.len());
                id
            }
            Err(err) => {
                counters.sessions_failed += datagrams;
                if opened {
                    sessions.abort(slot);
                }
                return Err(err);
            }
        },
    };
    let sent = reactor.send(id, upstream.addr, received.data, stride);
    counters.forwarded(
        len,
        stride,
        sent.as_ref().err().map(|err| (err.kind(), err.sent())),
    );
    sent?;
    Ok(None)
}

impl Upstream {
    fn socket(&self, slot: Slot) -> Option<SocketId> {
        self.sockets.get(slot.index()).copied().flatten()
    }

    /// Opens the socket of the session in `slot`, connected to the upstream
    /// so the kernel drops datagrams from anyone else.
    fn open(
        &mut self,
        reactor: &mut Reactor,
        slot: Slot,
        client: SocketAddr,
    ) -> Result<SocketId, udepe_transport::Error> {
        let id = reactor.connect(self.addr)?;
        let local = match reactor.local_addr(id) {
            Ok(local) => local,
            Err(err) => {
                reactor.close(id);
                return Err(err);
            }
        };
        let index = slot.index();
        if let Some(socket) = self.sockets.get_mut(index) {
            *socket = Some(id);
        } else {
            self.sockets.resize(index, None);
            self.sockets.push(Some(id));
        }
        self.slots.insert(id, slot);
        debug!("session {} opened via {local}", canonical(client));
        Ok(id)
    }

    /// Closes the socket of the session in `slot`, if it has one.
    fn close(&mut self, reactor: &mut Reactor, slot: Slot) {
        if let Some(id) = self.sockets.get_mut(slot.index()).and_then(Option::take) {
            reactor.close(id);
            self.slots.remove(&id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_fatal_errors_end_a_turn_or_a_session() {
        use AfterError::{Close, Fail, Refusal, Skip};
        let cases = [
            (ErrorKind::Dropped, Skip, Skip),
            (ErrorKind::Refused, Skip, Refusal),
            (ErrorKind::Unreachable, Skip, Skip),
            (ErrorKind::Oversized, Skip, Skip),
            (ErrorKind::Fatal, Fail, Close),
        ];
        for (kind, front, session) in cases {
            assert_eq!(after_error(Side::Front, kind), front, "{kind:?}");
            assert_eq!(after_error(Side::Session, kind), session, "{kind:?}");
        }
    }
}
