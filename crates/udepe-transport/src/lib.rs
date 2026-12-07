//! Batched, non-blocking UDP sockets behind a single-threaded readiness loop.
//!
//! A [`Reactor`] owns a poller and its sockets: callers open sockets on it,
//! poll it for readable ones, and receive and send in batches through it.
//! Failures carry an [`ErrorKind`] that says whether to carry on or stop.
//!
//! Dual-stack policy lives here: [`Reactor::bind`] on an IPv6 address also
//! accepts IPv4 traffic, and [`canonical`] turns the resulting IPv4-mapped
//! addresses back into IPv4 for display.
//!
//! # Fragmentation
//!
//! Every socket of this crate, including the one [`send_to`] opens, sends
//! datagrams unfragmented: with the don't-fragment bit, sized against the
//! outgoing interface's MTU rather than a path MTU estimate (on Linux,
//! `IP_PMTUDISC_PROBE` and its IPv6 counterpart). A datagram larger than that
//! MTU, or than UDP allows, fails with [`ErrorKind::Oversized`] instead of
//! leaving as IP fragments. Where the platform cannot forbid fragmentation,
//! the kernel's default applies.
//!
//! Module boundaries:
//! - `error` classifies OS errors.
//! - `socket` is the syscall seam: socket options and batched datagram I/O.
//!   Only it knows which system calls are used.
//! - `reactor` maps socket ids to sockets and readiness events to ids.
//!
//! There are no threads, locks or async runtime: everything is plain state
//! driven by the caller's loop. The one exception is [`Waker`], which other
//! threads use to interrupt a waiting [`Reactor::poll`].

// Code that handles datagrams must not be able to panic on what a peer sends.
#![cfg_attr(
    not(test),
    warn(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented
    )
)]

mod error;
mod reactor;
mod socket;

use std::io;
use std::net::{SocketAddr, ToSocketAddrs};

pub use error::{Error, ErrorKind, SendError};
pub use reactor::{RECV_BUDGET, Reactor, SocketId, Waker};
pub use socket::{Offload, Received, RecvBatch};

/// Largest possible UDP payload; receive buffers use this size.
pub const MAX_DATAGRAM: usize = u16::MAX as usize;

/// Resolves a host name or IP literal to its first address, in the system
/// resolver's order.
///
/// # Errors
///
/// Fails with [`ErrorKind::Fatal`] if resolution fails or yields no addresses.
pub fn resolve(host: &str, port: u16) -> Result<SocketAddr, Error> {
    resolve_all(host, port)?.into_iter().next().ok_or_else(|| {
        Error::fatal(io::Error::new(
            io::ErrorKind::NotFound,
            "no addresses found",
        ))
    })
}

/// Resolves a host name or IP literal to all its addresses, in the system
/// resolver's order, for a caller that prefers one address family.
///
/// # Errors
///
/// Fails with [`ErrorKind::Fatal`] if resolution fails.
pub fn resolve_all(host: &str, port: u16) -> Result<Vec<SocketAddr>, Error> {
    Ok((host, port)
        .to_socket_addrs()
        .map_err(Error::fatal)?
        .collect())
}

/// Returns IPv4-mapped IPv6 addresses (as dual-stack sockets report them) as
/// plain IPv4, for display.
#[must_use]
pub fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// Sends `data` to `dest` as a single datagram from an ephemeral local port
/// of `dest`'s family, returning the number of bytes sent.
///
/// The socket is set up like a [`Reactor`]'s, so the datagram is never
/// fragmented (see [Fragmentation](crate#fragmentation)), but it is blocking:
/// a full send buffer makes the call wait instead of dropping the datagram.
///
/// # Errors
///
/// Fails with [`ErrorKind::Fatal`] if no socket can be opened, or classified
/// like [`Reactor::send`] if the send fails: [`ErrorKind::Oversized`] for a
/// datagram too large to send unfragmented.
pub fn send_to(dest: SocketAddr, data: &[u8]) -> Result<usize, Error> {
    socket::send_once(dest, data)
}
