//! Lucene's query cache for the ranges that filter (`LRUQueryCache`, with the default
//! `UsageTrackingQueryCachingPolicy`). Once a range has filtered often enough, each large segment
//! keeps the documents it finds as a bit set, until the segment is gone or the room is needed.
//! The values are Lucene 10's defaults, which mongot keeps (`QueryCacheProvider.java:62-68`).

use std::collections::{HashMap, VecDeque};
use std::ops::Bound;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use indexmap::IndexSet;

use super::node::Node;
use super::segment::{Part, Segment};
use super::typed::Selected;
use super::window;
use super::{Engine, Occur, Predicate, Query, Value};

/// The cache of the process, as Lucene's `IndexSearcher.DEFAULT_QUERY_CACHE` is one for all
/// indexes (`IndexSearcher.java:83-99`).
pub static CACHE: LazyLock<FilterCache> = LazyLock::new(FilterCache::default);

/// At most this many distinct queries have cached documents (`IndexSearcher.java:96`).
const MAX_QUERIES: usize = 1000;
/// At most this many bytes, Lucene's estimate: `min(32 MB, 5 % of the heap)`
/// (`IndexSearcher.java:98`); this process has no heap limit.
const MAX_BYTES: usize = 1 << 25;
/// The uses the policy remembers (`UsageTrackingQueryCachingPolicy.java:112-114`).
const HISTORY: usize = 256;
/// The uses after which a query is cached: 5, and 5 - 1 for a `BooleanQuery`
/// (`UsageTrackingQueryCachingPolicy.java:122-138`).
const USES: usize = 5;
const BOOLEAN_USES: usize = USES - 1;
/// Segments with fewer documents are never cached (`LRUQueryCache.java:175-176`).
const MIN_SEGMENT: usize = 10_000;
/// A clause that costs more than this many times the lead of its conjunction is not cached
/// (`LRUQueryCache.java:176`, `LRUQueryCache.java:822-826`).
const SKIP_FACTOR: usize = 10;
/// Lucene's estimates of the memory of a map entry, of a linked one, and of a query
/// (`RamUsageEstimator.java:83`, `RamUsageEstimator.java:145-152`, compressed references).
const ENTRY_BYTES: usize = 16;
const LINKED_ENTRY_BYTES: usize = 24;
const QUERY_BYTES: usize = 1024;

/// The cache, with the policy that decides what goes in.
#[derive(Default)]
pub struct FilterCache {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// The keys of the last uses, oldest first, and how often each is among them
    /// (`FrequencyTrackingRingBuffer`).
    recent: VecDeque<String>,
    frequencies: HashMap<String, usize>,
    /// The keys with cached documents, least recently used first (`LRUQueryCache.uniqueQueries`).
    queries: IndexSet<String>,
    /// Per segment, its cached documents (`LRUQueryCache.cache`, by core key).
    leaves: HashMap<u64, Leaf>,
    bytes: usize,
}

/// The cached documents of one segment.
struct Leaf {
    /// Ties the documents to the segment they were found in: a cache entry never outlives it.
    segment: Weak<Segment>,
    docs: HashMap<String, Cached>,
}

/// The documents of a range in a segment, as a bit set, with their number.
#[derive(Clone)]
pub struct Cached {
    pub docs: Arc<Vec<u64>>,
    pub count: usize,
}

/// A clause the cache can keep: one that only filters, and the uses after which it is cached.
pub struct Filter {
    key: String,
    uses: usize,
}

impl Filter {
    /// What tells the clause apart from others: its path and predicate.
    pub fn key(&self) -> &str {
        &self.key
    }
}

/// The clause as the cache sees it, when Lucene would cache the query mongot builds for it.
pub fn filter(occur: Occur, query: &Query) -> Option<Filter> {
    match query {
        Query::Labeled(_, query) | Query::Boost(query, _) => filter(occur, query),
        Query::Typed(path, predicate) if matches!(occur, Occur::Filter | Occur::MustNot) => {
            Some(Filter { key: format!("{path}\0{predicate:?}"), uses: uses(predicate)? })
        }
        _ => None,
    }
}

/// The uses after which Lucene caches the query mongot builds for a predicate, or `None` when it
/// never does. A filter drops the constant score around it (`BooleanQuery.java:309-314`), and a
/// disjunction of one query is that query (`BooleanComposer.java:68-71`).
/// - Numbers and dates are a disjunction of an `IndexOrDocValuesQuery` and a point query
///   (`NumericRangeQueryFactory.java:63-68`, `RangeQueryUtils.java:34-47`), and so is each of
///   their values in `in` (`InQueryFactory.java:130-210`): a `BooleanQuery`.
/// - A string or UUID, and a range of object ids, is an `IndexOrDocValuesQuery`
///   (`EqualsQueryFactory.java:103-141`, `StringRangeQueryFactory.java:57-72`).
/// - An object id, a boolean or a null is a `TermQuery`, which is never cached
///   (`EqualsQueryFactory.java:64-86`, `UsageTrackingQueryCachingPolicy.java:56-60`), and so is
///   one value of those types in `in` (`InQueryFactory.java:88-92`).
fn uses(predicate: &Predicate) -> Option<usize> {
    let is_number = |value: &Value| matches!(value, Value::Long(_) | Value::Double(_) | Value::NanInteger | Value::Date(_));
    match predicate {
        Predicate::Range(lower, upper) => {
            let equal = matches!((lower, upper), (Bound::Included(lower), Bound::Included(upper)) if lower == upper);
            match bounded(lower).or(bounded(upper))? {
                value if is_number(value) => Some(BOOLEAN_USES),
                Value::Token(_) | Value::Uuid(_) => Some(USES),
                Value::ObjectId(_) if !equal => Some(USES),
                _ => None,
            }
        }
        Predicate::In(values) => (values.iter().any(is_number) || values.len() > 1).then_some(BOOLEAN_USES),
        Predicate::Near(..) | Predicate::Within(_) | Predicate::Relates(..) => None,
    }
}

fn bounded(bound: &Bound<Value>) -> Option<&Value> {
    match bound {
        Bound::Included(value) | Bound::Excluded(value) => Some(value),
        Bound::Unbounded => None,
    }
}

/// Replaces the clauses of a boolean query on one segment that have a key with their cached
/// documents, or caches them when the policy says so (`CachingWrapperWeight.scorerSupplier`).
pub fn apply(cache: &FilterCache, engine: &Engine, part: &Part, filters: &[Option<Filter>], clauses: &mut [(Occur, Node<'_>)]) {
    let ((segments, total), docs) = (engine.segments(), part.segment.len());
    if filters.iter().all(Option::is_none) || !eligible(docs, total, segments) {
        return;
    }
    let lead = clauses.iter().filter(|(occur, _)| matches!(occur, Occur::Must | Occur::Filter)).map(|(_, node)| node.lead_cost()).min();
    for ((_, node), filter) in clauses.iter_mut().zip(filters) {
        let (Some(Filter { key, uses }), Some(boost)) = (filter, constant_score(node)) else {
            continue;
        };
        if let Some(cached) = cache.get(part, key) {
            *node = Node::Same(cached.docs, Some(cached.count), boost);
            continue;
        }
        let cost = match &*node {
            Node::Check(checked, _) => checked.cost(),
            other => other.lead_cost(),
        };
        if !cache.should_cache(key, *uses) || cost / SKIP_FACTOR > lead.unwrap_or(cost) {
            continue;
        }
        let (found, count) = match &*node {
            Node::Check(checked, boost) => match checked.select(*boost, docs) {
                Selected::Same(found, count) => (Arc::new(found), count),
                _ => continue,
            },
            Node::Same(found, count, _) => (found.clone(), *count),
            _ => continue,
        };
        let count = count.unwrap_or_else(|| window::count(&found));
        cache.put(part, key, Cached { docs: found.clone(), count });
        *node = Node::Same(found, Some(count), boost);
    }
}

/// Whether a segment is worth caching: it is large, the bit sets of its index leave room for 5 in
/// the cache, and it has at least half the average number of documents
/// (`LRUQueryCache.java:180-197`, `LRUQueryCache.java:757-773`).
pub fn eligible(docs: usize, total: usize, segments: usize) -> bool {
    let average = total.checked_div(segments).unwrap_or(0);
    total / 8 * 5 < MAX_BYTES && docs >= MIN_SEGMENT && docs * 2 > average
}

impl FilterCache {
    /// Counts a use of a query, once per search (`UsageTrackingQueryCachingPolicy.onUse`).
    pub fn on_use(&self, key: &str) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.recent.len() == HISTORY
            && let Some(oldest) = inner.recent.pop_front()
            && let Some(frequency) = inner.frequencies.get_mut(&oldest)
        {
            *frequency -= 1;
            if *frequency == 0 {
                inner.frequencies.remove(&oldest);
            }
        }
        inner.recent.push_back(key.to_owned());
        *inner.frequencies.entry(key.to_owned()).or_default() += 1;
    }

    /// Whether a query has been used at least `uses` times lately (`shouldCache`).
    pub fn should_cache(&self, key: &str, uses: usize) -> bool {
        self.inner.lock().is_ok_and(|inner| inner.frequencies.get(key).copied().unwrap_or(0) >= uses)
    }

    /// The cached documents of a query in a segment; the query becomes the most recently used.
    pub fn get(&self, part: &Part, key: &str) -> Option<Cached> {
        let mut inner = self.inner.lock().ok()?;
        let leaf = inner.leaves.get(&part.key).filter(|leaf| is_of(leaf, part))?;
        let cached = leaf.docs.get(key)?.clone();
        let last = inner.queries.len().saturating_sub(1);
        if let Some(at) = inner.queries.get_index_of(key) {
            inner.queries.move_index(at, last);
        }
        Some(cached)
    }

    /// Keeps the documents of a query in a segment, then evicts the least recently used queries
    /// while there are too many or they take too much room (`putIfAbsent`, `evictIfNecessary`).
    pub fn put(&self, part: &Part, key: &str, cached: Cached) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        inner.forget_gone_segments();
        if inner.queries.insert(key.to_owned()) {
            inner.bytes += LINKED_ENTRY_BYTES + QUERY_BYTES;
        }
        if !inner.leaves.get(&part.key).is_some_and(|leaf| is_of(leaf, part)) {
            let leaf = Leaf { segment: Arc::downgrade(&part.segment), docs: HashMap::new() };
            inner.leaves.insert(part.key, leaf);
            inner.bytes += ENTRY_BYTES;
        }
        let bytes = ENTRY_BYTES + cached.docs.len() * 8;
        if inner.leaves.get_mut(&part.key).and_then(|leaf| leaf.docs.insert(key.to_owned(), cached)).is_none() {
            inner.bytes += bytes;
        }
        while inner.queries.len() > MAX_QUERIES || inner.bytes > MAX_BYTES {
            let Some(oldest) = inner.queries.shift_remove_index(0) else {
                break;
            };
            inner.bytes -= LINKED_ENTRY_BYTES + QUERY_BYTES;
            let removed: usize = inner
                .leaves
                .values_mut()
                .filter_map(|leaf| leaf.docs.remove(&oldest))
                .map(|cached| ENTRY_BYTES + cached.docs.len() * 8)
                .sum();
            inner.bytes -= removed;
        }
    }

    /// The number of cached bit sets and the bytes Lucene would count for the cache.
    #[cfg(test)]
    pub fn size(&self) -> (usize, usize) {
        self.inner.lock().map_or((0, 0), |inner| (inner.leaves.values().map(|leaf| leaf.docs.len()).sum(), inner.bytes))
    }
}

impl Inner {
    /// Drops the documents of the segments that are gone, as Lucene does when a segment's core
    /// closes (`LRUQueryCache.clearCoreCacheKey`).
    fn forget_gone_segments(&mut self) {
        let gone: Vec<u64> = self.leaves.iter().filter(|(_, leaf)| leaf.segment.strong_count() == 0).map(|(key, _)| *key).collect();
        for key in gone {
            if let Some(leaf) = self.leaves.remove(&key) {
                self.bytes -= ENTRY_BYTES + leaf.docs.values().map(|cached| ENTRY_BYTES + cached.docs.len() * 8).sum::<usize>();
            }
        }
    }
}

/// Whether cached documents were found in this very segment.
fn is_of(leaf: &Leaf, part: &Part) -> bool {
    std::ptr::eq(leaf.segment.as_ptr(), Arc::as_ptr(&part.segment))
}

/// The score of a clause whose documents all score the same.
fn constant_score(node: &Node<'_>) -> Option<f32> {
    match node {
        Node::Check(_, boost) | Node::Same(_, _, boost) => Some(*boost),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
