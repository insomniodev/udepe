//! Rate limits for repeated warnings, so a failure that hits every datagram
//! does not flood the log. Like the session table, it never reads the clock:
//! the caller passes in the time of the turn.

use std::fmt;
use std::time::{Duration, Instant};

/// How often a line of one kind may be logged.
const INTERVAL: Duration = Duration::from_secs(1);

/// Lets one line of a kind through per [`INTERVAL`] and counts the rest.
#[derive(Debug, Default)]
pub(crate) struct Throttle {
    /// When the last line was let through.
    last: Option<Instant>,
    /// Lines held back since then.
    suppressed: u64,
}

impl Throttle {
    /// Returns whether a line may be logged at `now`, with how many were
    /// held back since the last one that was; counts the line otherwise.
    pub(crate) fn admit(&mut self, now: Instant) -> Option<Suppressed> {
        if let Some(last) = self.last
            && now.saturating_duration_since(last) < INTERVAL
        {
            self.suppressed += 1;
            return None;
        }
        self.last = Some(now);
        Some(Suppressed(std::mem::take(&mut self.suppressed)))
    }
}

/// How many lines were held back, as the end of the next one that is
/// logged: nothing when there were none, ` (N more suppressed)` otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Suppressed(u64);

impl fmt::Display for Suppressed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            0 => Ok(()),
            n => write!(f, " ({n} more suppressed)"),
        }
    }
}

/// One throttle per kind of warning the relay logs.
#[derive(Debug, Default)]
pub(crate) struct Warnings {
    /// `forwarding from .. failed: ..`
    pub(crate) forward: Throttle,
    /// `receiving failed: ..`, on the listening socket.
    pub(crate) receive_front: Throttle,
    /// `session ..: upstream unreachable`
    pub(crate) unreachable: Throttle,
    /// `session ..: receive failed: ..`
    pub(crate) receive: Throttle,
    /// `session ..: reply failed: ..`
    pub(crate) reply: Throttle,
    /// `session for .. refused: ..`, for either limit per source.
    pub(crate) limited: Throttle,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// The suffix of each line let through at the given offsets, or None
    /// for a line held back.
    fn admitted(throttle: &mut Throttle, base: Instant, offsets: &[u64]) -> Vec<Option<String>> {
        offsets
            .iter()
            .map(|&t| throttle.admit(base + ms(t)).map(|s| s.to_string()))
            .collect()
    }

    #[test]
    fn one_line_per_second_reports_what_it_held_back() {
        let base = Instant::now();
        let mut throttle = Throttle::default();
        let first = admitted(&mut throttle, base, &[0, 1, 500, 999]);
        assert_eq!(first, [Some(String::new()), None, None, None]);

        let second = admitted(&mut throttle, base, &[1000, 1500]);
        assert_eq!(second, [Some(" (3 more suppressed)".to_owned()), None]);
    }

    #[test]
    fn a_quiet_period_starts_afresh() {
        let base = Instant::now();
        let mut throttle = Throttle::default();
        assert_eq!(admitted(&mut throttle, base, &[0]), [Some(String::new())]);

        // Long after the last line, with nothing held back: no suffix, and
        // the second after it is a new window.
        let later = admitted(&mut throttle, base, &[60_000, 60_001, 61_000]);
        let suffix = Some(" (1 more suppressed)".to_owned());
        assert_eq!(later, [Some(String::new()), None, suffix]);

        // What was held back is reported however late the next line comes.
        let again = admitted(&mut throttle, base, &[61_001, 120_000]);
        assert_eq!(again, [None, Some(" (1 more suppressed)".to_owned())]);
    }
}
