//! Timers, summaries and histograms.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use super::{Quantiles, WINDOW};

/// Of each power of two, the buckets that the quantiles are read from. The reference keeps one
/// significant digit too.
const PARTS: usize = 8;
const BUCKETS: usize = 62 * PARTS;
/// The window moves on by a third of its length.
const SLOTS: usize = 3;

/// The count, the sum, the recent maximum and, if asked for, the recent quantiles or the counts
/// per range of what was recorded.
#[derive(Debug)]
pub struct Distribution {
    count: AtomicU64,
    sum: AtomicU64,
    recent: [Slot; SLOTS],
    quantiles: Quantiles,
    ranges: Vec<(f64, AtomicU64)>,
    /// What one recorded unit is in the unit that is shown.
    scale: f64,
}

/// A [`Distribution`] of durations.
#[derive(Debug, Clone)]
pub struct Timer(pub(super) Arc<Distribution>);

/// What was recorded in a third of the window.
#[derive(Debug, Default)]
struct Slot {
    /// Which third since the start of the process this is.
    turn: AtomicU64,
    max: AtomicU64,
    buckets: OnceLock<Box<[AtomicU32]>>,
}

impl Timer {
    pub fn record(&self, elapsed: Duration) {
        self.0.record(u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX));
    }

    /// Records the time since `started`.
    pub fn since(&self, started: Instant) {
        self.record(started.elapsed());
    }

    /// How many times were recorded.
    #[cfg(test)]
    pub fn count(&self) -> u64 {
        self.0.count()
    }
}

impl Distribution {
    pub(super) fn timer(quantiles: Quantiles) -> Self {
        Self { scale: 1e-9, ..Self::summary(quantiles) }
    }

    pub(super) fn summary(quantiles: Quantiles) -> Self {
        let recent = Default::default();
        Self { count: AtomicU64::new(0), sum: AtomicU64::new(0), recent, quantiles, ranges: Vec::new(), scale: 1.0 }
    }

    pub(super) fn histogram(bounds: &[f64]) -> Self {
        let ranges = bounds.iter().chain(&[f64::INFINITY]).map(|bound| (*bound, AtomicU64::new(0)));
        Self { ranges: ranges.collect(), ..Self::summary(Quantiles::Hidden) }
    }

    pub(super) fn histogram_of_seconds(bounds: &[f64]) -> Self {
        Self { scale: 1e-9, ..Self::histogram(bounds) }
    }

    pub fn record(&self, value: u64) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum.fetch_add(value, Ordering::Relaxed);
        if let Some((_, range)) = self.ranges.iter().find(|(bound, _)| self.shown(value) <= *bound) {
            range.fetch_add(1, Ordering::Relaxed);
        }
        let turn = turn();
        let Some(slot) = usize::try_from(turn).ok().and_then(|turn| self.recent.get(turn % SLOTS)) else { return };
        if slot.turn.load(Ordering::Relaxed) != turn && slot.turn.swap(turn, Ordering::Relaxed) != turn {
            // Values that others record right now may be lost; only the recent maximum and
            // quantiles show that.
            slot.max.store(0, Ordering::Relaxed);
            slot.buckets.get().into_iter().flatten().for_each(|bucket| bucket.store(0, Ordering::Relaxed));
        }
        slot.max.fetch_max(value, Ordering::Relaxed);
        if self.quantiles == Quantiles::Shown {
            let buckets = slot.buckets.get_or_init(|| (0..BUCKETS).map(|_| AtomicU32::new(0)).collect());
            if let Some(bucket) = buckets.get(bucket_of(value)) {
                bucket.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Shows the tasks that run now instead of what was recorded, as Micrometer's
    /// `LongTaskTimer`: how many, their time together and the longest.
    pub fn show_running(&self, count: usize, together: Duration, longest: Duration) {
        let nanos = |time: Duration| u64::try_from(time.as_nanos()).unwrap_or(u64::MAX);
        self.count.store(count.try_into().unwrap_or(u64::MAX), Ordering::Relaxed);
        self.sum.store(nanos(together), Ordering::Relaxed);
        self.recent.iter().for_each(|slot| slot.max.store(0, Ordering::Relaxed));
        let turn = turn();
        if let Some(slot) = usize::try_from(turn).ok().and_then(|at| self.recent.get(at % SLOTS)) {
            slot.turn.store(turn, Ordering::Relaxed);
            slot.max.store(nanos(longest), Ordering::Relaxed);
        }
    }

    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    pub fn sum(&self) -> f64 {
        self.shown(self.sum.load(Ordering::Relaxed))
    }

    /// The largest value of the last minute.
    pub fn max(&self) -> f64 {
        self.shown(self.filled().map(|slot| slot.max.load(Ordering::Relaxed)).max().unwrap_or(0))
    }

    /// The quantiles of the last minute, if they are shown. They are zero when nothing was recorded.
    pub fn quantiles(&self) -> impl Iterator<Item = (f64, f64)> {
        let mut counts = vec![0_u64; if self.quantiles == Quantiles::Shown { BUCKETS } else { 0 }];
        for buckets in self.filled().filter_map(|slot| slot.buckets.get()) {
            counts.iter_mut().zip(buckets).for_each(|(sum, bucket)| *sum += u64::from(bucket.load(Ordering::Relaxed)));
        }
        let total: u64 = counts.iter().sum();
        let shown: &[u64] = if counts.is_empty() { &[] } else { &[50, 75, 90, 99] };
        shown.iter().map(move |percentile| {
            let mut rank = (total * percentile).div_ceil(100);
            let bucket = counts.iter().position(|count| {
                let found = rank > 0 && *count >= rank;
                rank = rank.saturating_sub(*count);
                found
            });
            (f64::from(u32::try_from(*percentile).unwrap_or(0)) / 100.0, self.shown(bucket.map_or(0, largest_in)))
        })
    }

    /// The ranges of a histogram, each with the count of all values up to its end.
    pub fn ranges(&self) -> impl Iterator<Item = (f64, u64)> {
        self.ranges.iter().scan(0, |sum, (bound, count)| {
            *sum += count.load(Ordering::Relaxed);
            Some((*bound, *sum))
        })
    }

    fn filled(&self) -> impl Iterator<Item = &Slot> {
        let oldest = (turn() + 1).saturating_sub(SLOTS.try_into().unwrap_or(0));
        self.recent.iter().filter(move |slot| slot.turn.load(Ordering::Relaxed) >= oldest.max(1))
    }

    #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a meter shows a double")]
    fn shown(&self, value: u64) -> f64 {
        value as f64 * self.scale
    }
}

/// The number of thirds of the window since the start of the process, from one.
fn turn() -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_secs() * 3 / WINDOW.as_secs() + 1
}

/// Values up to `PARTS` have a bucket of their own.
#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "the result is below BUCKETS")]
fn bucket_of(value: u64) -> usize {
    let shift = (u64::BITS - value.leading_zeros()).saturating_sub(4);
    shift as usize * PARTS + (value >> shift) as usize
}

fn largest_in(bucket: usize) -> u64 {
    let shift = (bucket / PARTS).saturating_sub(1);
    let first = u64::try_from(bucket - shift * PARTS).unwrap_or(0);
    ((first + 1) << shift).wrapping_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bucket_holds_the_values_up_to_its_largest_one() {
        for value in [0, 1, 7, 8, 15, 16, 17, 1000, 123_456_789, u64::MAX >> 1, u64::MAX] {
            let bucket = bucket_of(value);
            assert!(bucket < BUCKETS, "{value}");
            assert!(largest_in(bucket) >= value && (bucket == 0 || largest_in(bucket - 1) < value), "{value}");
        }
    }

    #[test]
    fn quantiles_are_within_an_eighth() {
        let timer = Distribution::timer(Quantiles::Shown);
        (1..=1000).for_each(|ms| timer.record(ms * 1_000_000));
        for (quantile, seconds) in timer.quantiles() {
            assert!((quantile..quantile * 1.13).contains(&seconds), "{quantile}: {seconds}");
        }
        assert_eq!((timer.count(), timer.max()), (1000, 1.0));
        assert!((timer.sum() - 500.5).abs() < 1e-9);
    }

    #[test]
    fn a_range_counts_everything_up_to_its_end() {
        let sizes = Distribution::histogram(&[10.0, 100.0]);
        [10, 11, 5000].into_iter().for_each(|size| sizes.record(size));
        assert_eq!(sizes.ranges().collect::<Vec<_>>(), [(10.0, 1), (100.0, 2), (f64::INFINITY, 3)]);
    }
}
