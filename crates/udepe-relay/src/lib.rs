//! Session-tracking UDP relay.
//!
//! Module boundaries:
//! - `sessions` is the session table ([`Sessions`]): which flow (client and
//!   local address) owns which slot, and when an idle session closes. It
//!   does no I/O and never reads the clock; time is passed in by the caller.
//! - `relay` is the loop ([`Relay`]): it drives a [`udepe_transport`]
//!   reactor with that table, reads the clock and logs session events
//!   through the [`log`] facade.
//! - `counters` holds what the relay has done ([`Snapshot`]); counting
//!   never changes what it does.
//! - `prefix` is [`Prefix`], the networks an allow-list is written in.
//! - `throttle` keeps repeated warnings from flooding the log.
//! - `error` is the relay's [`Error`].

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

use std::time::Duration;

mod counters;
mod error;
mod prefix;
mod relay;
mod sessions;
mod throttle;

pub use counters::{Failures, Snapshot};
pub use error::Error;
pub use prefix::{Prefix, PrefixError};
pub use relay::{Buffers, Config, Handle, Relay};
pub use sessions::{Flow, Limits, Refusal, Route, Sessions, Slot};
/// One classification for both crates.
pub use udepe_transport::ErrorKind;
/// What a [`Relay`] observer is shown.
pub use udepe_transport::Received;

/// How long a session that has had a reply may go without a datagram from its
/// client before it is closed, unless the caller picks otherwise.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a session that has never had a reply may go without a datagram
/// from its client before it is closed, unless the caller picks otherwise.
pub const DEFAULT_UNANSWERED_TIMEOUT: Duration = Duration::from_secs(10);

/// How many sessions may be open at once, unless the caller picks otherwise.
/// Each session holds a socket, so this also bounds the relay's sockets.
pub const DEFAULT_MAX_SESSIONS: usize = 4096;

/// Leading bits of an IPv4 client address that make up its source, which
/// [`Limits::source_sessions`] and [`Limits::source_open_rate`] apply to:
/// the whole address, since a sender seldom has more than one IPv4 address
/// to send from, while it can pick any port. An IPv4-mapped IPv6 address
/// counts as the IPv4 address it maps.
pub const SOURCE_PREFIX_V4: u8 = 32;

/// Leading bits of an IPv6 client address that make up its source, as
/// [`SOURCE_PREFIX_V4`]: a /64, since a host is commonly given a whole /64
/// and can send from any address in it at no cost, while a further /64
/// takes a further assignment.
pub const SOURCE_PREFIX_V6: u8 = 64;
