//! The `udepe` command line: send one datagram, listen and print datagrams,
//! and optionally relay them upstream with per-client sessions.
//!
//! Sockets and the event loop live in [`udepe_transport`]; sessions and the
//! relay loop live in `udepe_relay` (feature `forward`). What is here is the
//! application around them:
//! - [`cli`] is pure: it turns arguments into a [`cli::Command`] and does no I/O.
//! - [`output`] decides how a datagram is shown.
//! - [`listen`] runs the listen command and is the only module that writes
//!   data output; status goes through the [`log`] facade.
//! - [`diagnostics`] is where the binary sends that status: to stderr,
//!   without ever waiting for whoever reads it.
//! - [`stats`] turns counters into the stats line.
//! - [`control`] carries requests from outside the loop into it: stop, and
//!   report now.
//! - `limits` (feature `forward`) checks a relay's session limit against
//!   what the host lets the process open.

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

pub mod cli;
pub mod control;
pub mod diagnostics;
#[cfg(feature = "forward")]
pub mod limits;
pub mod listen;
pub mod output;
pub mod stats;
