//! What a relay has done, for monitoring. A [`Snapshot`] is plain data: the
//! relay keeps one up to date as it works and hands out copies. Counting
//! never changes what the relay does.
//!
//! Datagrams are counted one by one, also inside a buffer that holds several
//! of them: a buffer of `len` bytes cut at `stride` holds
//! `max(1, ceil(len / stride))` datagrams, as the transport sends and
//! receives them.

use std::time::Duration;

use udepe_transport::ErrorKind;

/// Counters of a [`Relay`](crate::Relay), from [`Relay::snapshot`](crate::Relay::snapshot).
///
/// Every field is cumulative since the relay was bound, or current, except
/// `longest_turn`, which covers the time since the previous snapshot.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Datagrams received from clients on the listening socket. A buffer the
    /// observer rejected is not counted, nor one from a denied source.
    pub client_datagrams: u64,
    /// Bytes of `client_datagrams`.
    pub client_bytes: u64,
    /// Of the client datagrams, those sent to the upstream.
    pub forwarded_datagrams: u64,
    /// Bytes of `forwarded_datagrams`.
    pub forwarded_bytes: u64,
    /// Of the client datagrams, those a send to the upstream failed for, by
    /// cause.
    pub forward_failures: Failures,
    /// Datagrams received from the upstream on session sockets, for a session
    /// that is open.
    pub reply_datagrams: u64,
    /// Bytes of `reply_datagrams`.
    pub reply_bytes: u64,
    /// Of the reply datagrams, those sent to their client.
    pub returned_datagrams: u64,
    /// Bytes of `returned_datagrams`.
    pub returned_bytes: u64,
    /// Of the reply datagrams, those a send to the client failed for, by
    /// cause.
    pub return_failures: Failures,
    /// ICMP refusals of earlier datagrams, reported on session sockets.
    pub upstream_refusals: u64,
    /// Receive calls that failed, on any socket, for a cause other than an
    /// upstream refusal.
    pub receive_errors: u64,
    /// Sessions open now.
    pub sessions: u64,
    /// The most sessions open at once.
    pub sessions_peak: u64,
    /// Sessions opened, each with its socket.
    pub sessions_opened: u64,
    /// Sessions closed for being idle.
    pub sessions_expired: u64,
    /// Sessions closed because their socket failed for good.
    pub sessions_aborted: u64,
    /// Client datagrams not forwarded because their session could not get a
    /// socket. They count in no `forward_failures` field.
    pub sessions_failed: u64,
    /// Client datagrams dropped because their sender had no session and the
    /// table was full. They count in no `forward_failures` field.
    pub sessions_refused: u64,
    /// Client datagrams dropped because their sender had no session and its
    /// source was at [`Limits::source_sessions`](crate::Limits::source_sessions)
    /// or [`Limits::source_open_rate`](crate::Limits::source_open_rate). They
    /// count in no `forward_failures` field.
    pub sessions_limited: u64,
    /// Datagrams received on the listening socket from a source that no
    /// prefix of a non-empty [`Config::allow`](crate::Config::allow)
    /// contains. They count nowhere else.
    pub denied_datagrams: u64,
    /// Datagrams one send call on the listening socket can carry now: 1
    /// without segmentation offload. It can fall at run time when the kernel
    /// refuses segmentation; read when the snapshot is taken.
    pub send_segments: u64,
    /// The longest time one turn spent handling events and expiring sessions,
    /// not counting the wait; since the previous snapshot.
    pub longest_turn: Duration,
}

/// Datagrams that failed to send, by [`ErrorKind`].
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Failures {
    /// [`ErrorKind::Dropped`]: the send buffer was full.
    pub dropped: u64,
    /// [`ErrorKind::Refused`]: the peer refused an earlier datagram.
    pub refused: u64,
    /// [`ErrorKind::Unreachable`]: no route to the peer.
    pub unreachable: u64,
    /// [`ErrorKind::Oversized`]: too large for the path or the protocol.
    pub oversized: u64,
    /// [`ErrorKind::Fatal`] and any other kind.
    pub other: u64,
}

impl Failures {
    fn add(&mut self, kind: ErrorKind, datagrams: u64) {
        let field = match kind {
            ErrorKind::Dropped => &mut self.dropped,
            ErrorKind::Refused => &mut self.refused,
            ErrorKind::Unreachable => &mut self.unreachable,
            ErrorKind::Oversized => &mut self.oversized,
            _ => &mut self.other,
        };
        *field += datagrams;
    }
}

/// A send that failed: its cause, and how many datagrams of the buffer went
/// out before it.
pub(crate) type Failure = (ErrorKind, usize);

impl Snapshot {
    /// Counts a buffer from a source the allow-list denies.
    pub(crate) fn denied(&mut self, len: usize, stride: usize) {
        self.denied_datagrams += datagrams(len, stride);
    }

    /// Counts a buffer received from a client and accepted by the observer;
    /// returns how many datagrams it holds.
    pub(crate) fn client(&mut self, len: usize, stride: usize) -> u64 {
        let datagrams = datagrams(len, stride);
        self.client_datagrams += datagrams;
        self.client_bytes += count(len);
        datagrams
    }

    /// Counts a client buffer handed to a send to the upstream.
    pub(crate) fn forwarded(&mut self, len: usize, stride: usize, failure: Option<Failure>) {
        let (datagrams, bytes) = sent(len, stride, failure);
        self.forwarded_datagrams += datagrams;
        self.forwarded_bytes += bytes;
        if let Some((kind, _)) = failure {
            self.forward_failures
                .add(kind, self::datagrams(len, stride).saturating_sub(datagrams));
        }
    }

    /// Counts a buffer received from the upstream for an open session.
    pub(crate) fn reply(&mut self, len: usize, stride: usize) {
        self.reply_datagrams += datagrams(len, stride);
        self.reply_bytes += count(len);
    }

    /// Counts a reply buffer handed to a send to its client.
    pub(crate) fn returned(&mut self, len: usize, stride: usize, failure: Option<Failure>) {
        let (datagrams, bytes) = sent(len, stride, failure);
        self.returned_datagrams += datagrams;
        self.returned_bytes += bytes;
        if let Some((kind, _)) = failure {
            self.return_failures
                .add(kind, self::datagrams(len, stride).saturating_sub(datagrams));
        }
    }

    /// Notes that a session opened, leaving `open` sessions.
    pub(crate) fn opened(&mut self, open: usize) {
        self.sessions_opened += 1;
        self.sessions_peak = self.sessions_peak.max(count(open));
    }

    /// Notes how long a turn spent working.
    pub(crate) fn turn(&mut self, spent: Duration) {
        self.longest_turn = self.longest_turn.max(spent);
    }
}

/// Datagrams in a buffer of `len` bytes cut at `stride`; a `stride` of zero
/// counts as one, as in the transport.
pub(crate) fn datagrams(len: usize, stride: usize) -> u64 {
    count(len.div_ceil(stride.max(1)).max(1))
}

/// Datagrams and bytes of a buffer that went out: all of them, or those
/// before the failure.
fn sent(len: usize, stride: usize, failure: Option<Failure>) -> (u64, u64) {
    let all = datagrams(len, stride);
    match failure {
        None => (all, count(len)),
        Some((_, sent)) => {
            let bytes = sent.saturating_mul(stride.max(1)).min(len);
            (count(sent).min(all), count(bytes))
        }
    }
}

fn count(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_hold_at_least_one_datagram() {
        assert_eq!(datagrams(0, 0), 1);
        assert_eq!(datagrams(0, 1200), 1);
        assert_eq!(datagrams(5, 0), 5);
        assert_eq!(datagrams(1200, 1200), 1);
        assert_eq!(datagrams(3600, 1200), 3);
        assert_eq!(datagrams(3601, 1200), 4);
    }

    #[test]
    fn coalesced_buffers_count_each_datagram() {
        let mut counters = Snapshot::default();
        assert_eq!(counters.client(2500, 1000), 3);
        counters.forwarded(2500, 1000, None);
        counters.reply(10, 4);
        counters.returned(10, 4, None);

        let expected = Snapshot {
            client_datagrams: 3,
            client_bytes: 2500,
            forwarded_datagrams: 3,
            forwarded_bytes: 2500,
            reply_datagrams: 3,
            reply_bytes: 10,
            returned_datagrams: 3,
            returned_bytes: 10,
            ..Snapshot::default()
        };
        assert_eq!(counters, expected);
    }

    #[test]
    fn partial_sends_split_the_buffer() {
        let mut counters = Snapshot::default();
        // Four datagrams: 1000, 1000, 1000, 500 bytes; two went out.
        counters.forwarded(3500, 1000, Some((ErrorKind::Dropped, 2)));
        assert_eq!(counters.forwarded_datagrams, 2);
        assert_eq!(counters.forwarded_bytes, 2000);
        assert_eq!(counters.forward_failures.dropped, 2);

        // The failure on the last, short datagram.
        counters.returned(3500, 1000, Some((ErrorKind::Oversized, 3)));
        assert_eq!(counters.returned_datagrams, 3);
        assert_eq!(counters.returned_bytes, 3000);
        assert_eq!(counters.return_failures.oversized, 1);

        // Nothing went out of a single empty datagram.
        counters.forwarded(0, 0, Some((ErrorKind::Fatal, 0)));
        assert_eq!(counters.forwarded_datagrams, 2);
        assert_eq!(counters.forward_failures.other, 1);
    }

    #[test]
    fn failures_count_by_kind() {
        let mut failures = Failures::default();
        for kind in [
            ErrorKind::Dropped,
            ErrorKind::Refused,
            ErrorKind::Unreachable,
            ErrorKind::Oversized,
            ErrorKind::Fatal,
        ] {
            failures.add(kind, 1);
        }
        failures.add(ErrorKind::Fatal, 2);
        let expected = Failures {
            dropped: 1,
            refused: 1,
            unreachable: 1,
            oversized: 1,
            other: 3,
        };
        assert_eq!(failures, expected);
    }

    #[test]
    fn peak_and_longest_turn_keep_the_maximum() {
        let mut counters = Snapshot::default();
        counters.opened(1);
        counters.opened(3);
        counters.opened(2);
        assert_eq!((counters.sessions_opened, counters.sessions_peak), (3, 3));

        counters.turn(Duration::from_millis(5));
        counters.turn(Duration::from_millis(2));
        assert_eq!(counters.longest_turn, Duration::from_millis(5));
    }
}
