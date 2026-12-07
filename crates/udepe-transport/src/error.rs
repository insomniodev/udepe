//! Errors of the transport and their classification. Callers decide whether to
//! retry, carry on or stop from an [`ErrorKind`]; the OS error stays inside
//! for display.

use std::{error, fmt, io};

/// `ENOBUFS`, which the standard library leaves uncategorized: its number on
/// Linux, and elsewhere the one the BSD family and macOS share.
const ENOBUFS: i32 = if cfg!(any(target_os = "linux", target_os = "android")) {
    105
} else {
    55
};

/// A failed transport operation.
///
/// Displays the underlying OS error's message unchanged and converts back into
/// the [`io::Error`] it wraps.
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    io: io::Error,
}

/// What a caller can do about an [`Error`]. After any kind but
/// [`ErrorKind::Fatal`] the socket is still usable.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// The kernel had no room: a full send buffer, or no buffer memory left.
    /// The datagram was dropped (on receive: nothing was read). The socket
    /// is still usable and later datagrams may succeed. (EAGAIN on send,
    /// ENOBUFS, ENOMEM)
    Dropped,
    /// The peer refused an earlier datagram. Each refusal is reported once;
    /// the socket is still usable and its queue may hold more.
    /// (ECONNREFUSED)
    Refused,
    /// No route to the peer. The socket is still usable, for this peer once
    /// a route exists. (EHOSTUNREACH, ENETUNREACH)
    Unreachable,
    /// The datagram exceeds what the path or the protocol can carry and was
    /// not sent. The socket is still usable for smaller ones. (EMSGSIZE)
    Oversized,
    /// Anything else, including setup and resolution failures. Retrying the
    /// same operation is not expected to help; a socket that reported it
    /// should be closed.
    Fatal,
}

impl Error {
    /// An error of an operation that has no meaningful classification, such
    /// as setting up a socket or resolving a name.
    pub(crate) fn fatal(io: io::Error) -> Self {
        Self {
            kind: ErrorKind::Fatal,
            io,
        }
    }

    /// An error of sending or receiving a datagram, classified by its cause.
    pub(crate) fn classify(io: io::Error) -> Self {
        let kind = if quinn_udp::is_msg_size_err(&io) {
            ErrorKind::Oversized
        } else if io.raw_os_error() == Some(ENOBUFS) {
            ErrorKind::Dropped
        } else {
            match io.kind() {
                io::ErrorKind::WouldBlock | io::ErrorKind::OutOfMemory => ErrorKind::Dropped,
                io::ErrorKind::ConnectionRefused => ErrorKind::Refused,
                io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => {
                    ErrorKind::Unreachable
                }
                _ => ErrorKind::Fatal,
            }
        };
        Self { kind, io }
    }

    /// The error of an operation on a socket id that has been closed.
    pub(crate) fn closed() -> Self {
        Self::fatal(io::Error::new(io::ErrorKind::NotFound, "socket is closed"))
    }

    /// Returns how the failure is classified.
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.io.fmt(f)
    }
}

/// No `source`: the message already is the OS error's, so a reporter that
/// walks the chain prints it once.
impl error::Error for Error {}

impl From<Error> for io::Error {
    fn from(err: Error) -> Self {
        err.io
    }
}

/// A failed send, with how many datagrams of the call went out before it
/// failed.
#[derive(Debug)]
pub struct SendError {
    error: Error,
    sent: usize,
}

impl SendError {
    /// A send that failed with `io` after `sent` datagrams went out.
    pub(crate) fn new(io: io::Error, sent: usize) -> Self {
        Self {
            error: Error::classify(io),
            sent,
        }
    }

    /// A send on a socket id that has been closed.
    pub(crate) fn closed() -> Self {
        Self {
            error: Error::closed(),
            sent: 0,
        }
    }

    /// Returns how many datagrams went out before the failure.
    #[must_use]
    pub fn sent(&self) -> usize {
        self.sent
    }

    /// Returns how the failure is classified.
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        self.error.kind
    }
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl error::Error for SendError {}

impl From<SendError> for Error {
    fn from(err: SendError) -> Self {
        err.error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind_of(io: io::Error) -> ErrorKind {
        Error::classify(io).kind()
    }

    /// Causes that cannot be provoked without privileges or memory pressure,
    /// classified from the error the OS would return.
    #[test]
    fn classifies_errors_by_cause() {
        assert_eq!(
            kind_of(io::ErrorKind::WouldBlock.into()),
            ErrorKind::Dropped
        );
        assert_eq!(
            kind_of(io::ErrorKind::OutOfMemory.into()),
            ErrorKind::Dropped
        );
        let enobufs = io::Error::from_raw_os_error(ENOBUFS);
        assert_eq!(kind_of(enobufs), ErrorKind::Dropped);
        let refused = io::ErrorKind::ConnectionRefused.into();
        assert_eq!(kind_of(refused), ErrorKind::Refused);
        let host = io::ErrorKind::HostUnreachable.into();
        assert_eq!(kind_of(host), ErrorKind::Unreachable);
        let net = io::ErrorKind::NetworkUnreachable.into();
        assert_eq!(kind_of(net), ErrorKind::Unreachable);
        assert_eq!(kind_of(io::ErrorKind::Other.into()), ErrorKind::Fatal);
        assert_eq!(
            Error::fatal(io::ErrorKind::WouldBlock.into()).kind(),
            ErrorKind::Fatal
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn classifies_linux_errnos() {
        let errno = |code| kind_of(io::Error::from_raw_os_error(code));
        assert_eq!(errno(105), ErrorKind::Dropped, "ENOBUFS");
        assert_eq!(errno(12), ErrorKind::Dropped, "ENOMEM");
        assert_eq!(errno(11), ErrorKind::Dropped, "EAGAIN");
        assert_eq!(errno(90), ErrorKind::Oversized, "EMSGSIZE");
        assert_eq!(errno(111), ErrorKind::Refused, "ECONNREFUSED");
        assert_eq!(errno(113), ErrorKind::Unreachable, "EHOSTUNREACH");
        assert_eq!(errno(101), ErrorKind::Unreachable, "ENETUNREACH");
        assert_eq!(errno(9), ErrorKind::Fatal, "EBADF");
    }
}
