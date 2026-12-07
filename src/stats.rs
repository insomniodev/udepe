//! The stats line: what the listen loop has done so far, as one line of
//! `name=value` pairs for a program to read, and when to write it.

use std::fmt::Write;
use std::time::{Duration, Instant};

#[cfg(feature = "forward")]
use udepe_relay::{Failures, Snapshot};

/// Returns `stats: ` followed by each field as `name=value`, separated by
/// spaces and ended by a line break.
#[must_use]
pub fn line(fields: &[(&str, u64)]) -> String {
    let mut line = String::from("stats:");
    for (name, value) in fields {
        // Writing to a string cannot fail.
        let _ = write!(line, " {name}={value}");
    }
    line.push('\n');
    line
}

/// Returns the stats line of a relay: every counter of `snapshot`, with send
/// failures by direction and cause and the longest turn in microseconds,
/// then how many status lines were discarded.
#[cfg(feature = "forward")]
#[must_use]
pub fn relay_line(snapshot: &Snapshot, diagnostics_discarded: u64) -> String {
    let Failures {
        dropped: forward_dropped,
        refused: forward_refused,
        unreachable: forward_unreachable,
        oversized: forward_oversized,
        other: forward_other,
        ..
    } = snapshot.forward_failures;
    let Failures {
        dropped: return_dropped,
        refused: return_refused,
        unreachable: return_unreachable,
        oversized: return_oversized,
        other: return_other,
        ..
    } = snapshot.return_failures;
    let longest_turn = snapshot.longest_turn.as_micros();
    line(&[
        ("client_datagrams", snapshot.client_datagrams),
        ("client_bytes", snapshot.client_bytes),
        ("forwarded_datagrams", snapshot.forwarded_datagrams),
        ("forwarded_bytes", snapshot.forwarded_bytes),
        ("forward_dropped", forward_dropped),
        ("forward_refused", forward_refused),
        ("forward_unreachable", forward_unreachable),
        ("forward_oversized", forward_oversized),
        ("forward_other", forward_other),
        ("reply_datagrams", snapshot.reply_datagrams),
        ("reply_bytes", snapshot.reply_bytes),
        ("returned_datagrams", snapshot.returned_datagrams),
        ("returned_bytes", snapshot.returned_bytes),
        ("return_dropped", return_dropped),
        ("return_refused", return_refused),
        ("return_unreachable", return_unreachable),
        ("return_oversized", return_oversized),
        ("return_other", return_other),
        ("upstream_refusals", snapshot.upstream_refusals),
        ("receive_errors", snapshot.receive_errors),
        ("sessions", snapshot.sessions),
        ("sessions_peak", snapshot.sessions_peak),
        ("sessions_opened", snapshot.sessions_opened),
        ("sessions_expired", snapshot.sessions_expired),
        ("sessions_aborted", snapshot.sessions_aborted),
        ("sessions_failed", snapshot.sessions_failed),
        ("sessions_refused", snapshot.sessions_refused),
        ("sessions_limited", snapshot.sessions_limited),
        ("denied_datagrams", snapshot.denied_datagrams),
        ("send_segments", snapshot.send_segments),
        (
            "longest_turn_us",
            u64::try_from(longest_turn).unwrap_or(u64::MAX),
        ),
        ("diagnostics_discarded", diagnostics_discarded),
    ])
}

/// Returns the stats line of a listener that does not relay.
#[must_use]
pub fn listen_line(
    datagrams: u64,
    bytes: u64,
    receive_errors: u64,
    diagnostics_discarded: u64,
) -> String {
    line(&[
        ("client_datagrams", datagrams),
        ("client_bytes", bytes),
        ("receive_errors", receive_errors),
        ("diagnostics_discarded", diagnostics_discarded),
    ])
}

/// When the next stats line is due, for a loop that writes one per interval.
#[derive(Debug, Clone, Copy)]
pub struct Schedule {
    interval: Option<Duration>,
    next: Option<Instant>,
}

impl Schedule {
    /// A schedule of one line per `interval` from `now` on, or of none.
    #[must_use]
    pub fn new(interval: Option<Duration>, now: Instant) -> Self {
        Self {
            interval,
            next: interval.and_then(|interval| now.checked_add(interval)),
        }
    }

    /// How long the loop may wait at `now` before a line is due; `None` if
    /// none ever is.
    #[must_use]
    pub fn timeout(&self, now: Instant) -> Option<Duration> {
        self.next.map(|next| next.saturating_duration_since(now))
    }

    /// Returns whether a line is due at `now`, and if so schedules the next
    /// one interval later, or one interval after `now` if that has passed
    /// too.
    pub fn due(&mut self, now: Instant) -> bool {
        let (Some(interval), Some(next)) = (self.interval, self.next) else {
            return false;
        };
        if now < next {
            return false;
        }
        let following = next.checked_add(interval).filter(|&at| at > now);
        self.next = following.or_else(|| now.checked_add(interval));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_fields_in_order() {
        assert_eq!(line(&[("a", 1), ("b_c", 0)]), "stats: a=1 b_c=0\n");
        assert_eq!(line(&[]), "stats:\n");
    }

    #[cfg(feature = "forward")]
    #[test]
    fn relay_line_names_each_counter_once() {
        let line = relay_line(&Snapshot::default(), 7);
        let fields: Vec<_> = line
            .strip_prefix("stats: ")
            .and_then(|line| line.strip_suffix('\n'))
            .unwrap()
            .split(' ')
            .map(|field| field.split_once('=').unwrap())
            .collect();
        let mut names: Vec<_> = fields.iter().map(|(name, _)| name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), fields.len());
        assert!(fields.starts_with(&[("client_datagrams", "0"), ("client_bytes", "0")]));
        assert_eq!(fields.last(), Some(&("diagnostics_discarded", "7")));
    }

    #[test]
    fn listen_line_starts_like_a_relay_line() {
        assert_eq!(
            listen_line(2, 30, 1, 0),
            "stats: client_datagrams=2 client_bytes=30 receive_errors=1 diagnostics_discarded=0\n"
        );
    }

    #[test]
    fn lines_are_due_once_per_interval() {
        let base = Instant::now();
        let s = Duration::from_secs;
        let mut schedule = Schedule::new(Some(s(10)), base);
        assert_eq!(schedule.timeout(base), Some(s(10)));
        assert_eq!(schedule.timeout(base + s(4)), Some(s(6)));
        assert!(!schedule.due(base + s(9)));
        assert!(schedule.due(base + s(10)));
        assert!(!schedule.due(base + s(10)));
        assert_eq!(schedule.timeout(base + s(11)), Some(s(9)));

        // A loop that fell behind gets one line, not one per missed interval.
        assert!(schedule.due(base + s(45)));
        assert!(!schedule.due(base + s(46)));
        assert_eq!(schedule.timeout(base + s(46)), Some(s(9)));
    }

    #[test]
    fn no_interval_means_no_lines() {
        let base = Instant::now();
        let mut schedule = Schedule::new(None, base);
        assert_eq!(schedule.timeout(base), None);
        assert!(!schedule.due(base + Duration::from_secs(1_000_000)));
    }
}
