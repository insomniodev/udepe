//! Per-client tracking of which sequence numbers have arrived, to tell
//! duplicates and reordering apart in constant memory. Only the most recent
//! `WINDOW` sequences below the highest seen are remembered.

/// Sequences remembered below the highest one seen, as a bit per sequence.
pub const WINDOW: u64 = 1 << 16;

const WORDS: usize = (WINDOW / 64) as usize;

/// How a reply's sequence relates to those seen before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    /// Higher than every sequence seen so far.
    InOrder,
    /// Lower than the highest seen, and not seen before. A sequence more than
    /// [`WINDOW`] below the highest can no longer be checked and is assumed
    /// to be new.
    Reordered,
    /// Seen before.
    Duplicate,
}

/// Sequences seen on one client, as a ring of bits indexed by sequence.
#[derive(Debug, Clone)]
pub struct Window {
    highest: Option<u64>,
    seen: Box<[u64]>,
}

impl Default for Window {
    fn default() -> Self {
        Self::new()
    }
}

impl Window {
    /// Creates a window with nothing seen.
    #[must_use]
    pub fn new() -> Self {
        Self {
            highest: None,
            seen: vec![0; WORDS].into_boxed_slice(),
        }
    }

    /// Records `seq` as seen and classifies it.
    pub fn record(&mut self, seq: u64) -> Arrival {
        match self.highest {
            Some(highest) if seq <= highest => {
                if highest - seq >= WINDOW {
                    return Arrival::Reordered;
                }
                if self.set(seq) {
                    Arrival::Duplicate
                } else {
                    Arrival::Reordered
                }
            }
            highest => {
                // Forget what the window slides past; at most once per slot.
                let from = highest.map_or(0, |h| h + 1);
                for s in from.max(seq.saturating_sub(WINDOW - 1))..seq {
                    self.clear(s);
                }
                self.clear(seq);
                self.set(seq);
                self.highest = Some(seq);
                Arrival::InOrder
            }
        }
    }

    /// Sets the bit for `seq`, returning whether it was already set.
    fn set(&mut self, seq: u64) -> bool {
        let (word, bit) = slot(seq);
        let was = self.seen[word] & bit != 0;
        self.seen[word] |= bit;
        was
    }

    fn clear(&mut self, seq: u64) {
        let (word, bit) = slot(seq);
        self.seen[word] &= !bit;
    }
}

/// Returns the word and bit mask for `seq`.
fn slot(seq: u64) -> (usize, u64) {
    let seq = seq % WINDOW;
    // Lossless: below WINDOW / 64.
    let word = usize::try_from(seq / 64).unwrap_or(0);
    (word, 1 << (seq % 64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_order_duplicates_and_reordering() {
        let mut w = Window::new();
        assert_eq!(w.record(0), Arrival::InOrder);
        assert_eq!(w.record(2), Arrival::InOrder);
        assert_eq!(w.record(2), Arrival::Duplicate);
        assert_eq!(w.record(1), Arrival::Reordered);
        assert_eq!(w.record(1), Arrival::Duplicate);
        assert_eq!(w.record(0), Arrival::Duplicate);
        assert_eq!(w.record(3), Arrival::InOrder);
    }

    #[test]
    fn first_sequence_may_be_anywhere() {
        let mut w = Window::new();
        assert_eq!(w.record(5), Arrival::InOrder);
        assert_eq!(w.record(4), Arrival::Reordered);
    }

    #[test]
    fn slots_are_reused_as_the_window_slides() {
        let mut w = Window::new();
        assert_eq!(w.record(1), Arrival::InOrder);
        // Shares a slot with 1; must not look like a duplicate.
        assert_eq!(w.record(WINDOW + 1), Arrival::InOrder);
        assert_eq!(w.record(WINDOW + 1), Arrival::Duplicate);
        // Within the window but never seen, though its slot once was set.
        assert_eq!(w.record(WINDOW + 1 - 1), Arrival::Reordered);
        // Too old to check: assumed new.
        assert_eq!(w.record(1), Arrival::Reordered);
        // A jump far ahead clears everything behind it.
        assert_eq!(w.record(10 * WINDOW), Arrival::InOrder);
        assert_eq!(w.record(10 * WINDOW - 1), Arrival::Reordered);
    }
}
