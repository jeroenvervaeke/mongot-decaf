//! Meters that Java registers and never records in, so that a scrape shows them as Java's does:
//! at 0, or `NaN` for a gauge without a value.

use std::sync::Once;

use super::{Quantiles, counter, histogram, summary, timer};

/// The meters of the queries of all materialized views, and of what only Lucene indexes record,
/// as `MaterializedViewIndexFactory` registers them with the first view: Java never queries a view
/// nor indexes it with Lucene. One per line: kind, name, unit or buckets, tags.
const VIEWS: &str = include_str!("unrecorded_views.txt");

/// Registers the meters that exist from the start.
pub fn register() {
    // `vectorRescoringFailureCount` has no caller; the dispatcher's `IndexDirectoryHelper` is never
    // used.
    drop(counter("index.stats.query.vectorRescoringFailureCount", &[]));
    drop(counter("initialsync.dispatcher.unreadableDroppedIndexes", &[]));
    for cause in ["corruptIndex", "incompatibleCodec", "incompatibleIndexFormat"] {
        drop(counter("initialsync.dispatcher.unreadableIndexRecoveries", &[("unreadableIndexCause", cause)]));
    }
}

/// Registers, once, the meters of [`VIEWS`].
pub fn register_views() {
    static VIEWS_SHOWN: Once = Once::new();
    VIEWS_SHOWN.call_once(|| VIEWS.lines().for_each(register_line));
}

/// Registers the meter of one line of [`VIEWS`].
fn register_line(line: &str) {
    let mut words = line.split(' ');
    let (kind, name) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
    let mut rest: Vec<&str> = words.collect();
    let extra = rest.first().filter(|word| !word.contains('=')).copied();
    if extra.is_some() {
        rest.remove(0);
    }
    let tags: Vec<(&str, &str)> = rest.iter().filter_map(|tag| tag.split_once('=')).collect();
    match (kind, extra) {
        ("counter", _) => drop(counter(name, &tags)),
        ("summary+", _) => drop(summary(name, &tags)),
        ("timer+", Some(unit)) => drop(timer(name, unit, &tags, Quantiles::Shown)),
        ("histogram", Some(buckets)) => {
            // Leaked once: a histogram keeps its buckets for the life of the process.
            let buckets: &'static [f64] = buckets.split(',').filter_map(|bucket| bucket.parse().ok()).collect::<Vec<_>>().leak();
            drop(histogram(name, &tags, buckets));
        }
        _ => {}
    }
}
