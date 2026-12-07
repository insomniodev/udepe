//! Why a relay turn failed: the transport, or the caller's observer. Both
//! are classified with the transport's [`ErrorKind`], so callers decide what
//! to do from one enum.

use std::{error, fmt, io};

use udepe_transport::ErrorKind;

/// A failed relay operation.
///
/// Three things end a [`Relay::turn`](crate::Relay::turn) with an error:
/// waiting for sockets fails, a receive on the listening socket fails with
/// [`ErrorKind::Fatal`], or the observer fails. Any other failure is counted
/// in the relay's [`Snapshot`](crate::Snapshot), logged, and the turn goes
/// on.
///
/// Displays the inner error's message unchanged.
#[non_exhaustive]
#[derive(Debug)]
pub enum Error {
    /// The transport failed: setting up, waiting, or a fatal receive error
    /// on the listening socket.
    Transport(udepe_transport::Error),
    /// The observer returned an error.
    Observer(io::Error),
}

impl Error {
    /// Returns how the failure is classified; an observer's error is
    /// [`ErrorKind::Fatal`].
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Transport(err) => err.kind(),
            Self::Observer(_) => ErrorKind::Fatal,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(err) => err.fmt(f),
            Self::Observer(err) => err.fmt(f),
        }
    }
}

/// No `source`: the message already is the inner error's, so a reporter that
/// walks the chain prints it once.
impl error::Error for Error {}

impl From<udepe_transport::Error> for Error {
    fn from(err: udepe_transport::Error) -> Self {
        Self::Transport(err)
    }
}

impl From<Error> for io::Error {
    fn from(err: Error) -> Self {
        match err {
            Error::Transport(err) => err.into(),
            Error::Observer(err) => err,
        }
    }
}
