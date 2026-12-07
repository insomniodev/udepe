//! The readiness loop: a poller and the sockets registered with it, addressed
//! by [`SocketId`]. Sockets live in a slot table whose index is also their
//! poll token, so a lookup is an index plus a generation check, and a slot
//! freed by [`Reactor::close`] is reused before the table grows.
//!
//! Work is bounded per socket per poll: a socket stays ready from the event
//! that reported it until a receive finds its queue empty, and each poll lets
//! it make at most [`RECV_BUDGET`] receive calls. A busy socket then cannot
//! starve the others, and what a caller leaves unread is reported again.

use std::cell::Cell;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use mio::{Events, Interest, Poll, Token};

use crate::error::{Error, SendError};
use crate::socket::{Offload, RecvBatch, Socket};

/// Readiness events collected per poll.
const EVENT_CAPACITY: usize = 1024;

/// Token of the waker; socket tokens are slot indices, which never get there.
const WAKE: Token = Token(usize::MAX);

/// Successful [`Reactor::recv`] calls per socket per [`Reactor::poll`].
///
/// One call takes up to a batch of buffers (32 on Linux, each holding up to
/// 64 coalesced datagrams), so a busy socket hands over up to 128 buffers per
/// poll. A poll costs about as much as one receive call, so a flooded socket
/// spends at most a fifth of its calls polling, and every other ready socket
/// gets its turn after at most this many calls on each busy one.
pub const RECV_BUDGET: usize = 4;

/// Opaque handle to a socket of one [`Reactor`]. The id of a closed socket
/// never addresses a socket opened later, even when its storage is reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SocketId {
    slot: usize,
    generation: u64,
}

/// A single-threaded readiness loop that owns its sockets. Not shared between
/// threads; other threads reach it only through a [`Waker`].
pub struct Reactor {
    poll: Poll,
    events: Events,
    slots: Vec<Slot>,
    /// Empty entries of `slots`, most recently freed last.
    free: Vec<usize>,
    /// Sockets ready since the last poll: those still readable from before
    /// it, then those it reported, rotated by one per poll.
    ready: Vec<SocketId>,
    /// Position in `ready` of the next socket to hand out.
    next: usize,
    /// Counts polls, so a socket is listed at most once per poll and its
    /// receive budget is renewed once per poll.
    polls: u64,
    /// Whether sockets send with segmentation offload.
    offload: bool,
    waker: Arc<mio::Waker>,
}

/// Makes a [`Reactor`]'s current or next [`Reactor::poll`] return promptly.
/// The one part of a reactor that other threads may use.
#[derive(Debug, Clone)]
pub struct Waker {
    inner: Arc<mio::Waker>,
}

impl Waker {
    /// Makes the reactor's current poll, or else its next one, return
    /// promptly. The wake itself makes no socket ready. An error of the
    /// underlying wake is ignored: there is nothing a caller could do about
    /// it.
    pub fn wake(&self) {
        let _ = self.inner.wake();
    }
}

struct Slot {
    socket: Option<Socket>,
    /// Bumped on close, so ids of earlier sockets in this slot no longer match.
    generation: u64,
    /// The poll that last listed this slot as ready.
    listed: u64,
    /// Set by a readiness event, cleared when a receive finds the queue
    /// empty. Cells, because receiving takes `&Reactor` so that a batch can
    /// be sent on while it is being read.
    readable: Cell<bool>,
    /// The poll that `received` counts for.
    budget_poll: Cell<u64>,
    /// Successful receive calls during `budget_poll`.
    received: Cell<usize>,
}

impl Slot {
    fn open(socket: Socket) -> Self {
        Self {
            socket: Some(socket),
            generation: 0,
            listed: 0,
            readable: Cell::new(false),
            budget_poll: Cell::new(0),
            received: Cell::new(0),
        }
    }
}

impl Reactor {
    /// Creates a reactor with no sockets. Its sockets use segmentation
    /// offload and receive coalescing where the platform has them.
    ///
    /// # Errors
    ///
    /// Fails if the OS poller or its waker cannot be created.
    pub fn new() -> Result<Self, Error> {
        Self::with_offload(true)
    }

    /// Creates a reactor whose sockets send one datagram per system call.
    ///
    /// Receive coalescing stays on where the platform has it: the socket
    /// layer always asks for it and cannot switch it off again, so a receive
    /// buffer may still hold several datagrams, see [`Reactor::offload`].
    ///
    /// # Errors
    ///
    /// Fails if the OS poller or its waker cannot be created.
    pub fn without_offload() -> Result<Self, Error> {
        Self::with_offload(false)
    }

    fn with_offload(offload: bool) -> Result<Self, Error> {
        let poll = Poll::new().map_err(Error::fatal)?;
        let waker = mio::Waker::new(poll.registry(), WAKE).map_err(Error::fatal)?;
        Ok(Self {
            poll,
            events: Events::with_capacity(EVENT_CAPACITY),
            slots: Vec::new(),
            free: Vec::new(),
            ready: Vec::with_capacity(EVENT_CAPACITY),
            next: 0,
            polls: 0,
            offload,
            waker: Arc::new(waker),
        })
    }

    /// Returns a handle that other threads can use to interrupt
    /// [`Reactor::poll`].
    #[must_use]
    pub fn waker(&self) -> Waker {
        Waker {
            inner: Arc::clone(&self.waker),
        }
    }

    /// Binds a socket on `addr`. An IPv6 address also accepts IPv4 traffic
    /// (dual stack); its senders then show up as IPv4-mapped addresses, see
    /// [`canonical`](crate::canonical).
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::Fatal`](crate::ErrorKind::Fatal) if the socket
    /// cannot be created, bound or registered.
    pub fn bind(&mut self, addr: SocketAddr) -> Result<SocketId, Error> {
        let socket = Socket::bind(addr, self.offload).map_err(Error::fatal)?;
        self.insert(socket)
    }

    /// Opens a socket on an ephemeral local port of `peer`'s family,
    /// restricted to exchanging datagrams with `peer`: the kernel drops
    /// datagrams from anyone else.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::Fatal`](crate::ErrorKind::Fatal) if the socket
    /// cannot be created, connected or registered.
    pub fn connect(&mut self, peer: SocketAddr) -> Result<SocketId, Error> {
        let socket = Socket::connect(peer, self.offload).map_err(Error::fatal)?;
        self.insert(socket)
    }

    /// Closes the socket. A no-op on an id that is already closed.
    pub fn close(&mut self, id: SocketId) {
        let Some(slot) = self.slots.get_mut(id.slot) else {
            return;
        };
        if slot.generation != id.generation {
            return;
        }
        if let Some(mut socket) = slot.socket.take() {
            // Closing the socket deregisters it too; this only makes it explicit.
            let _ = self.poll.registry().deregister(socket.source());
            slot.generation += 1;
            slot.readable.set(false);
            self.free.push(id.slot);
        }
    }

    /// Returns the address the socket is bound to.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::Fatal`](crate::ErrorKind::Fatal) on a closed
    /// id or if the OS cannot report the address.
    pub fn local_addr(&self, id: SocketId) -> Result<SocketAddr, Error> {
        self.socket(id)
            .ok_or_else(Error::closed)?
            .local_addr()
            .map_err(Error::fatal)
    }

    /// Asks the kernel for a receive buffer of `bytes` on the socket and
    /// returns the size it granted, which can differ: Linux doubles the
    /// request for its bookkeeping and caps it at a system limit.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::Fatal`](crate::ErrorKind::Fatal) on a closed
    /// id or if the OS rejects the request.
    pub fn set_recv_buffer(&self, id: SocketId, bytes: usize) -> Result<usize, Error> {
        self.socket(id)
            .ok_or_else(Error::closed)?
            .set_recv_buffer(bytes)
            .map_err(Error::fatal)
    }

    /// Asks the kernel for a send buffer of `bytes` on the socket and returns
    /// the size it granted, as [`Reactor::set_recv_buffer`] does.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::Fatal`](crate::ErrorKind::Fatal) on a closed
    /// id or if the OS rejects the request.
    pub fn set_send_buffer(&self, id: SocketId, bytes: usize) -> Result<usize, Error> {
        self.socket(id)
            .ok_or_else(Error::closed)?
            .set_send_buffer(bytes)
            .map_err(Error::fatal)
    }

    /// Returns how many datagrams one send call and one receive buffer of the
    /// socket can carry right now.
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::Fatal`](crate::ErrorKind::Fatal) on a closed
    /// id.
    pub fn offload(&self, id: SocketId) -> Result<Offload, Error> {
        Ok(self.socket(id).ok_or_else(Error::closed)?.offload())
    }

    /// Waits up to `timeout` (`None`: until something is readable) and
    /// collects the sockets that became readable, for [`Reactor::next_ready`].
    ///
    /// Sockets still readable from earlier polls (left unread, or with their
    /// receive budget used up) stay ready: while there are any, the poll does
    /// not wait, but still collects new events. An interrupted wait returns
    /// `Ok` with only those sockets ready, and so does a wait ended by a
    /// [`Waker`].
    ///
    /// # Errors
    ///
    /// Fails with [`ErrorKind::Fatal`](crate::ErrorKind::Fatal) if the OS
    /// poller fails.
    pub fn poll(&mut self, timeout: Option<Duration>) -> Result<(), Error> {
        let slots = &self.slots;
        self.ready
            .retain(|&id| slot_of(slots, id).is_some_and(|(slot, _)| slot.readable.get()));
        let timeout = if self.ready.is_empty() {
            timeout
        } else {
            Some(Duration::ZERO)
        };
        self.next = 0;
        self.polls += 1;
        for id in &self.ready {
            if let Some(slot) = self.slots.get_mut(id.slot) {
                slot.listed = self.polls;
            }
        }
        match self.poll.poll(&mut self.events, timeout) {
            Ok(()) => {
                // The waker's token matches no slot: a wake only ends the wait.
                for event in &self.events {
                    let Token(index) = event.token();
                    if let Some(slot) = self.slots.get_mut(index)
                        && slot.socket.is_some()
                    {
                        slot.readable.set(true);
                        if slot.listed != self.polls {
                            slot.listed = self.polls;
                            self.ready.push(SocketId {
                                slot: index,
                                generation: slot.generation,
                            });
                        }
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(Error::fatal(err)),
        }
        // Whoever went first last time goes last this time.
        if !self.ready.is_empty() {
            self.ready.rotate_left(1);
        }
        Ok(())
    }

    /// Returns the next ready socket: each socket made readable by the last
    /// [`Reactor::poll`] or still readable from before it, at most once per
    /// poll and never one closed since. The order rotates between polls.
    pub fn next_ready(&mut self) -> Option<SocketId> {
        while let Some(&id) = self.ready.get(self.next) {
            self.next += 1;
            if self.socket(id).is_some() {
                return Some(id);
            }
        }
        None
    }

    /// Fills `batch` with what is queued on `id`, replacing its contents.
    ///
    /// Returns `Ok(false)`, with `batch` empty, once nothing is queued, on a
    /// closed id, and after [`RECV_BUDGET`] successful calls on `id` since the
    /// last [`Reactor::poll`]. In the last case, and after an error, the socket
    /// stays ready and the next poll reports it again without waiting, so a
    /// caller can read each ready socket until `false` and then poll, or stop
    /// early, without losing what is still queued.
    ///
    /// # Errors
    ///
    /// Fails if receiving fails for any reason other than an empty queue or
    /// an interrupted call (which is retried), classified by cause: an ICMP
    /// refusal of an earlier datagram, surfacing on a connected socket, is
    /// [`ErrorKind::Refused`](crate::ErrorKind::Refused), and a lack of kernel
    /// memory is [`ErrorKind::Dropped`](crate::ErrorKind::Dropped). The queue
    /// may hold more.
    pub fn recv(&self, id: SocketId, batch: &mut RecvBatch) -> Result<bool, Error> {
        let Some((slot, socket)) = slot_of(&self.slots, id) else {
            batch.clear();
            return Ok(false);
        };
        if slot.budget_poll.get() != self.polls {
            slot.budget_poll.set(self.polls);
            slot.received.set(0);
        }
        if slot.received.get() >= RECV_BUDGET {
            batch.clear();
            return Ok(false);
        }
        match socket.recv(batch) {
            Ok(true) => {
                slot.received.set(slot.received.get() + 1);
                Ok(true)
            }
            Ok(false) => {
                slot.readable.set(false);
                Ok(false)
            }
            Err(err) => Err(Error::classify(err)),
        }
    }

    /// Sends `data` to `dest` as datagrams of `stride` bytes, the last
    /// possibly shorter; empty data is one empty datagram, and a `stride` of
    /// zero counts as one. Uses segmentation offload when the batch fits,
    /// otherwise one call per datagram. Datagrams are never fragmented, see
    /// [Fragmentation](crate#fragmentation).
    ///
    /// # Errors
    ///
    /// Fails if a send fails, with how many datagrams went out before it.
    /// [`ErrorKind::Dropped`](crate::ErrorKind::Dropped) means the send buffer
    /// is full; a closed id is [`ErrorKind::Fatal`](crate::ErrorKind::Fatal).
    pub fn send(
        &self,
        id: SocketId,
        dest: SocketAddr,
        data: &[u8],
        stride: usize,
    ) -> Result<(), SendError> {
        self.socket(id)
            .ok_or_else(SendError::closed)?
            .send(None, dest, data, stride)
    }

    /// Like [`Reactor::send`], with `source` as the datagrams' source
    /// address instead of one the kernel picks. `source` must be an address
    /// of this host, typically the [`Received::local`](crate::Received::local)
    /// of what is being answered; on a dual-stack socket it may be IPv4 when
    /// `dest` is IPv4-mapped.
    ///
    /// # Errors
    ///
    /// As [`Reactor::send`]; a `source` the kernel rejects (one not of this
    /// host, or of the wrong family) fails the send.
    pub fn send_from(
        &self,
        id: SocketId,
        source: IpAddr,
        dest: SocketAddr,
        data: &[u8],
        stride: usize,
    ) -> Result<(), SendError> {
        self.socket(id)
            .ok_or_else(SendError::closed)?
            .send(Some(source), dest, data, stride)
    }

    fn socket(&self, id: SocketId) -> Option<&Socket> {
        slot_of(&self.slots, id).map(|(_, socket)| socket)
    }

    /// Registers `socket` in a free slot, or a new one if none is free.
    fn insert(&mut self, mut socket: Socket) -> Result<SocketId, Error> {
        let index = self.free.last().copied().unwrap_or(self.slots.len());
        self.poll
            .registry()
            .register(socket.source(), Token(index), Interest::READABLE)
            .map_err(Error::fatal)?;
        let generation = if let Some(slot) = self.slots.get_mut(index) {
            self.free.pop();
            slot.socket = Some(socket);
            slot.received.set(0);
            slot.generation
        } else {
            self.slots.push(Slot::open(socket));
            0
        };
        Ok(SocketId {
            slot: index,
            generation,
        })
    }
}

/// The slot of `id` and its socket, unless the socket has been closed.
fn slot_of(slots: &[Slot], id: SocketId) -> Option<(&Slot, &Socket)> {
    let slot = slots
        .get(id.slot)
        .filter(|slot| slot.generation == id.generation)?;
    Some((slot, slot.socket.as_ref()?))
}
