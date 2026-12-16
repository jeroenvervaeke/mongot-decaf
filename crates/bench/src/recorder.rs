//! Latency histograms and error counts per query class, from the scheduled send time.

use std::collections::BTreeMap;
use std::time::Duration;

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

/// The longest latency a histogram holds; replies take at most the 10 s timeout.
const MAX_MICROS: u64 = 60_000_000;

/// Why a request did not count as a latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorKind {
    /// Code 489 or gRPC `RESOURCE_EXHAUSTED`.
    Shed,
    /// No reply within 10 s.
    Timeout,
    /// Any other error reply or broken stream.
    Failed,
    /// An arrival beyond the in-flight limit of drains.
    Dropped,
}

/// The histograms and errors of one phase.
#[derive(Debug, Clone, Default)]
pub struct Recorder {
    classes: BTreeMap<String, ClassRecord>,
}

#[derive(Debug, Clone)]
struct ClassRecord {
    latency: Histogram<u64>,
    errors: BTreeMap<ErrorKind, u64>,
}

/// The summary of one class in one round, as the report and the statistics use it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassSummary {
    pub count: u64,
    pub errors: BTreeMap<ErrorKind, u64>,
    pub p50_us: u64,
    pub p90_us: u64,
    pub p99_us: u64,
    pub p999_us: u64,
    pub max_us: u64,
    pub mean_us: f64,
}

impl Recorder {
    pub fn latency(&mut self, class: &str, latency: Duration) {
        let micros = u64::try_from(latency.as_micros()).unwrap_or(MAX_MICROS);
        self.class(class)
            .latency
            .saturating_record(micros.clamp(1, MAX_MICROS));
    }

    pub fn error(&mut self, class: &str, kind: ErrorKind) {
        *self.class(class).errors.entry(kind).or_default() += 1;
    }

    /// Adds another recorder's counts, such as one of a concurrent task.
    pub fn merge(&mut self, other: &Recorder) {
        for (class, record) in &other.classes {
            let mine = self.class(class);
            // Both histograms have the same bounds, so adding cannot fail.
            if mine.latency.add(&record.latency).is_err() {
                tracing::warn!(class, "cannot merge histograms with different bounds");
            }
            for (kind, n) in &record.errors {
                *mine.errors.entry(*kind).or_default() += n;
            }
        }
    }

    /// Every class, and `*` for all classes together.
    pub fn summaries(&self) -> BTreeMap<String, ClassSummary> {
        let mut all = ClassRecord::new();
        let mut out = BTreeMap::new();
        for (class, record) in &self.classes {
            out.insert(class.clone(), record.summary());
            if all.latency.add(&record.latency).is_err() {
                tracing::warn!(class, "cannot merge histograms with different bounds");
            }
            for (kind, n) in &record.errors {
                *all.errors.entry(*kind).or_default() += n;
            }
        }
        if !self.classes.is_empty() {
            out.insert(ALL_CLASSES.to_owned(), all.summary());
        }
        out
    }

    fn class(&mut self, class: &str) -> &mut ClassRecord {
        self.classes
            .entry(class.to_owned())
            .or_insert_with(ClassRecord::new)
    }
}

/// The key of the summary over all classes.
pub const ALL_CLASSES: &str = "*";

impl ClassSummary {
    /// Errors as a fraction of all requests.
    pub fn error_rate(&self) -> f64 {
        let errors: u64 = self.errors.values().sum();
        let total = self.count + errors;
        if total == 0 {
            0.0
        } else {
            to_f64(errors) / to_f64(total)
        }
    }
}

impl ClassRecord {
    fn new() -> Self {
        Self {
            latency: new_histogram(),
            errors: BTreeMap::new(),
        }
    }

    fn summary(&self) -> ClassSummary {
        let h = &self.latency;
        ClassSummary {
            count: h.len(),
            errors: self.errors.clone(),
            p50_us: h.value_at_quantile(0.50),
            p90_us: h.value_at_quantile(0.90),
            p99_us: h.value_at_quantile(0.99),
            p999_us: h.value_at_quantile(0.999),
            max_us: h.max(),
            mean_us: h.mean(),
        }
    }
}

#[expect(
    clippy::expect_used,
    reason = "1 µs to 60 s at 3 significant digits are constant, valid bounds"
)]
fn new_histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, MAX_MICROS, 3).expect("valid histogram bounds")
}

/// Counts are far below 2^53, so the conversion is exact.
pub fn to_f64(n: u64) -> f64 {
    let high = u32::try_from(n >> 32).unwrap_or(u32::MAX);
    let low = u32::try_from(n & 0xFFFF_FFFF).unwrap_or(u32::MAX);
    f64::from(high) * 4_294_967_296.0 + f64::from(low)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarises_each_class_and_all_together() {
        let mut r = Recorder::default();
        for ms in 1..=100 {
            r.latency("a", Duration::from_millis(ms));
        }
        r.latency("b", Duration::from_secs(1));
        r.error("b", ErrorKind::Shed);
        let s = r.summaries();
        assert_eq!(s["a"].count, 100);
        assert!(
            (49_900..=50_100).contains(&s["a"].p50_us),
            "{}",
            s["a"].p50_us
        );
        assert!(
            (98_900..=99_100).contains(&s["a"].p99_us),
            "{}",
            s["a"].p99_us
        );
        assert_eq!(s["*"].count, 101);
        assert_eq!(s["*"].errors[&ErrorKind::Shed], 1);
        assert!((s["b"].error_rate() - 0.5).abs() < 1e-12);
    }

    #[test]
    fn merging_adds_counts() {
        let mut a = Recorder::default();
        a.latency("x", Duration::from_millis(5));
        a.error("x", ErrorKind::Timeout);
        let mut b = Recorder::default();
        b.latency("x", Duration::from_millis(7));
        b.error("x", ErrorKind::Timeout);
        a.merge(&b);
        let s = a.summaries();
        assert_eq!((s["x"].count, s["x"].errors[&ErrorKind::Timeout]), (2, 2));
    }

    #[test]
    fn counts_convert_exactly() {
        assert_eq!(to_f64(0), 0.0);
        assert_eq!(to_f64(5_000_000_123), 5_000_000_123.0);
    }
}
