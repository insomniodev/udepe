//! Fixed-size log-linear histogram for latencies. Every power of two is
//! split into `2^SUB_BITS` equal buckets, so a bucket is never wider than
//! 1/128 of the values it holds and a reported value is within 0.4% of a
//! recorded one. Memory is constant whatever is recorded.

/// Linear buckets per power of two, as a power of two.
const SUB_BITS: u32 = 7;
const SUB: u64 = 1 << SUB_BITS;
/// Enough buckets for every `u64`: values below `SUB` map one to one, then
/// one row of `SUB` buckets per remaining power of two.
const BUCKETS: usize = ((64 - SUB_BITS + 1) as usize) << SUB_BITS;

/// Counts of recorded values in log-linear buckets.
#[derive(Debug, Clone)]
pub struct Histogram {
    counts: Box<[u64]>,
    total: u64,
    max: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new()
    }
}

impl Histogram {
    /// Creates an empty histogram.
    #[must_use]
    pub fn new() -> Self {
        Self {
            counts: vec![0; BUCKETS].into_boxed_slice(),
            total: 0,
            max: 0,
        }
    }

    /// Records one value.
    pub fn record(&mut self, value: u64) {
        self.counts[index(value)] += 1;
        self.total += 1;
        self.max = self.max.max(value);
    }

    /// Returns the number of recorded values.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.total
    }

    /// Returns the largest recorded value exactly, or 0 if there is none.
    #[must_use]
    pub fn max(&self) -> u64 {
        self.max
    }

    /// Returns the value below which `permille` thousandths of the recorded
    /// values fall, or 0 if there is none. The value is the middle of the
    /// bucket holding that rank, capped at the largest recorded value.
    #[must_use]
    pub fn quantile(&self, permille: u64) -> u64 {
        if self.total == 0 {
            return 0;
        }
        let rank = (u128::from(self.total) * u128::from(permille.min(1000))).div_ceil(1000);
        let rank = u64::try_from(rank).unwrap_or(u64::MAX).max(1);
        let mut seen = 0;
        for (i, &count) in self.counts.iter().enumerate() {
            seen += count;
            if seen >= rank {
                let (low, width) = bucket(i);
                return (low + (width - 1) / 2).min(self.max);
            }
        }
        self.max
    }
}

/// Returns the bucket holding `value`.
fn index(value: u64) -> usize {
    if value < SUB {
        // Lossless: below SUB.
        return usize::try_from(value).unwrap_or(0);
    }
    let shift = value.ilog2() - SUB_BITS;
    let sub = (value >> shift) - SUB;
    usize::try_from((u64::from(shift) + 1) * SUB + sub).unwrap_or(BUCKETS - 1)
}

/// Returns the lowest value of bucket `i` and how many values it spans.
fn bucket(i: usize) -> (u64, u64) {
    let i = i as u64;
    if i < SUB {
        return (i, 1);
    }
    let shift = i / SUB - 1;
    ((SUB + i % SUB) << shift, 1 << shift)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_tile_the_whole_range() {
        let mut next = 0;
        for i in 0..BUCKETS {
            let (low, width) = bucket(i);
            assert_eq!(low, next, "gap before bucket {i}");
            assert_eq!(index(low), i);
            assert_eq!(index(low + (width - 1)), i);
            next = low.wrapping_add(width);
        }
        assert_eq!(next, 0, "the last bucket ends at u64::MAX");
    }

    #[test]
    fn quantiles_are_within_half_a_percent() {
        let mut h = Histogram::new();
        assert_eq!(h.quantile(500), 0);
        for v in 1..=100_000u64 {
            h.record(v * 37);
        }
        assert_eq!(h.count(), 100_000);
        assert_eq!(h.max(), 3_700_000);
        let cases = [
            (500, 1_850_000),
            (900, 3_330_000),
            (990, 3_663_000),
            (1000, 3_700_000),
        ];
        for (permille, exact) in cases {
            let got = h.quantile(permille);
            // Within 0.5%: 200 times the error is below the exact value.
            assert!(
                got.abs_diff(exact) * 200 < exact,
                "p{permille}: {got} vs {exact}"
            );
        }
    }

    #[test]
    fn small_values_are_exact() {
        let mut h = Histogram::new();
        for v in [3, 3, 5, 9] {
            h.record(v);
        }
        assert_eq!(h.quantile(500), 3);
        assert_eq!(h.quantile(750), 5);
        assert_eq!(h.quantile(990), 9);
    }
}
