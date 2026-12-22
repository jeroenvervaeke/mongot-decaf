//! The meters of the process, as Micrometer names and shapes them in the reference, for the
//! Prometheus endpoint and for FTDC.
//!
//! A part of the server asks once for a handle, such as `counter("command.unknownCommands", &[])`,
//! and keeps it. Recording through a handle only touches atomics. [`count`] looks the handle up
//! first, which is for what happens rarely.

pub mod commands;
pub mod config;
mod distribution;
pub mod embedding;
pub mod features;
pub mod index;
pub mod merges;
pub mod metadata;
pub mod oplog;
pub mod progress;
mod registry;
pub mod replication;
pub mod server;
pub mod sessions;
pub mod synonyms;
mod system;
pub mod unrecorded;
pub mod view;
pub mod view_writes;

pub use system::memory_total;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub use distribution::{Distribution, Timer};
use registry::{Family, Meter};
pub use registry::{before_reading, forget, forget_all, render, sample};

/// Every meter for a scrape. The scrape counts in its timer once its text is made, so the text
/// shows the scrapes before it (`PrometheusServer`).
pub fn scrape() -> String {
    let started = std::time::Instant::now();
    let text = render();
    scrapes().since(started);
    text
}

/// The timer of scrapes, which the metrics server shows from its start.
pub fn scrapes() -> Timer {
    timer("prometheus.server.scraping.timer", "milliseconds", &[], Quantiles::Shown)
}

/// Registers the meters that show from the start, and reports on the process and the machine.
pub fn start(data_path: &std::path::Path) {
    std::sync::LazyLock::force(&commands::COMMANDS);
    std::sync::LazyLock::force(&commands::QUERIES);
    std::sync::LazyLock::force(&index::INDEXES);
    std::sync::LazyLock::force(&merges::MERGES);
    std::sync::LazyLock::force(&oplog::OPLOG);
    std::sync::LazyLock::force(&sessions::SESSIONS);
    std::sync::LazyLock::force(&config::CONFIG);
    std::sync::LazyLock::force(&config::LIFECYCLE);
    unrecorded::register();
    view_writes::register();
    std::sync::LazyLock::force(&replication::SYNCS);
    std::sync::LazyLock::force(&server::SERVER);
    std::sync::LazyLock::force(&synonyms::SYNONYMS);
    features::register();
    replication::show_running_syncs();
    crate::replication::mongod::show_overload_rejections();
    // The regular expressions here take linear time, so they need no limit that can be exceeded.
    counter("synonymSync.regexAnalysisLimitExceeded", &[]);
    system::start(data_path);
}

/// How long a maximum and a quantile look back (`PrometheusConfig.step`).
const WINDOW: Duration = Duration::from_secs(60);

type Tags<'a> = &'a [(&'a str, &'a str)];

/// A number that only grows.
#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    pub fn inc(&self) {
        self.add(1);
    }

    pub fn add(&self, amount: u64) {
        self.0.fetch_add(amount, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A number that goes up and down.
#[derive(Debug, Default)]
pub struct Gauge(AtomicU64);

impl Gauge {
    pub fn set(&self, value: f64) {
        self.0.store(value.to_bits(), Ordering::Relaxed);
    }

    pub fn set_count(&self, count: usize) {
        self.set(float(count));
    }

    /// Adds one until the guard is dropped.
    pub fn hold(self: &Arc<Self>) -> Held {
        self.hold_amount(1.0)
    }

    /// Takes one off until the guard is dropped.
    pub fn hold_one_less(self: &Arc<Self>) -> Held {
        self.hold_amount(-1.0)
    }

    fn hold_amount(self: &Arc<Self>, amount: f64) -> Held {
        self.add(amount);
        Held(self.clone(), amount)
    }

    pub fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }

    pub fn add(&self, amount: f64) {
        let sum = |bits| Some((f64::from_bits(bits) + amount).to_bits());
        // The closure always gives a value, so this always succeeds.
        self.0.fetch_update(Ordering::Relaxed, Ordering::Relaxed, sum).ok();
    }
}

/// What a gauge holds until this is dropped. See [`Gauge::hold`].
#[derive(Debug)]
pub struct Held(Arc<Gauge>, f64);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.add(-self.1);
    }
}

/// Whether a timer or a summary shows its 50th, 75th, 90th and 99th percentile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quantiles {
    Shown,
    Hidden,
}

pub fn counter(name: &str, tags: Tags) -> Arc<Counter> {
    counter_in("", name, tags)
}

/// A counter whose name has its unit before `_total`.
fn counter_in(unit: &str, name: &str, tags: Tags) -> Arc<Counter> {
    registry::meter(name, unit, tags, Family::Counter, Meter::counter, Default::default)
}

pub fn gauge(name: &str, tags: Tags) -> Arc<Gauge> {
    gauge_in("", name, tags)
}

/// A gauge whose name ends with its unit.
pub fn gauge_in(unit: &'static str, name: &str, tags: Tags) -> Arc<Gauge> {
    registry::meter(name, unit, tags, Family::Gauge, Meter::gauge, Default::default)
}

/// A timer that is shown in seconds. `unit` is the value of its tag `timeUnit`, which in the
/// reference does not change the unit either.
pub fn timer(name: &str, unit: &str, tags: Tags, quantiles: Quantiles) -> Timer {
    let tags = [tags, &[("timeUnit", unit)]].concat();
    Timer(registry::meter(name, "seconds", &tags, Family::Summary, Meter::distribution, || Distribution::timer(quantiles)))
}

/// A timer without quantiles and without the tag `timeUnit`, as Micrometer's own ones are.
pub fn timer_without_unit(name: &str, tags: Tags) -> Timer {
    let new = || Distribution::timer(Quantiles::Hidden);
    Timer(registry::meter(name, "seconds", tags, Family::Summary, Meter::distribution, new))
}

/// The distribution of whole numbers, such as sizes.
pub fn summary(name: &str, tags: Tags) -> Arc<Distribution> {
    registry::meter(name, "", tags, Family::Summary, Meter::distribution, || Distribution::summary(Quantiles::Shown))
}

/// The distribution of whole numbers over the ranges that end at `bounds`.
pub fn histogram(name: &str, tags: Tags, bounds: &'static [f64]) -> Arc<Distribution> {
    registry::meter(name, "", tags, Family::Histogram, Meter::distribution, || Distribution::histogram(bounds))
}

/// A [`histogram`] of durations. Its name says the unit, so none is added.
pub fn histogram_of_seconds(name: &str, tags: Tags, bounds: &'static [f64]) -> Arc<Distribution> {
    registry::meter(name, "", tags, Family::Histogram, Meter::distribution, || Distribution::histogram_of_seconds(bounds))
}

/// Adds one to a counter that is looked up, for what happens rarely.
pub fn count(name: &str, tags: Tags) {
    counter(name, tags).inc();
}

/// Records in a timer that is looked up, for what takes much longer than that.
pub fn record(name: &str, tags: Tags, elapsed: Duration) {
    timer(name, "seconds", tags, Quantiles::Hidden).record(elapsed);
}

#[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a gauge holds a double")]
pub fn float(count: usize) -> f64 {
    count as f64
}

/// Groups of handles that exist from the start, so that a meter shows zero before its first use.
macro_rules! meters {
    ($($(#[$doc:meta])* $group:ident: $type:ident { $($field:ident: $kind:ty = $meter:expr;)* })*) => {$(
        $(#[$doc])*
        pub struct $type { $(pub $field: $kind,)* }

        pub static $group: std::sync::LazyLock<$type> = std::sync::LazyLock::new(|| $type { $($field: $meter,)* });
    )*};
}
pub(crate) use meters;
