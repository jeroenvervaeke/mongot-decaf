//! Lucene's query cache for the ranges that filter (`LRUQueryCache`, with the default
//! `UsageTrackingQueryCachingPolicy`). Once a range has filtered often enough, each large segment
//! keeps the documents it finds as a bit set, until the segment is gone or the room is needed.
//! The values are Lucene 10's defaults, which mongot keeps (`QueryCacheProvider.java:62-68`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use indexmap::IndexSet;

use super::node::Node;
use super::segment::{Part, Segment};
use super::typed::Selected;
use super::window;
use super::{Engine, Occur, Predicate, Query};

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
/// The uses after which a range is cached. mongot makes a range of numbers or dates a disjunction
/// of `IndexOrDocValuesQuery` and point queries (`RangeQueryUtils.java:34-47`,
/// `NumericRangeQueryFactory.java:63-68`); in a filter its constant score falls away
/// (`BooleanQuery.java:309-314`), which leaves a `BooleanQuery`: cached after 5 - 1 uses
/// (`UsageTrackingQueryCachingPolicy.java:122-138`).
const MIN_FREQUENCY: usize = 4;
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

/// The key of a clause the cache can keep: a range of numbers or dates that only filters.
pub fn key(occur: Occur, query: &Query) -> Option<String> {
    match query {
        Query::Labeled(_, query) | Query::Boost(query, _) => key(occur, query),
        Query::Typed(path, predicate @ Predicate::Range(..)) if matches!(occur, Occur::Filter | Occur::MustNot) => {
            Some(format!("{path}\0{predicate:?}"))
        }
        _ => None,
    }
}

/// Replaces the clauses of a boolean query on one segment that have a key with their cached
/// documents, or caches them when the policy says so (`CachingWrapperWeight.scorerSupplier`).
pub fn apply(cache: &FilterCache, engine: &Engine, part: &Part, keys: &[Option<String>], clauses: &mut [(Occur, Node<'_>)]) {
    let ((segments, total), docs) = (engine.segments(), part.segment.len());
    if keys.iter().all(Option::is_none) || !eligible(docs, total, segments) {
        return;
    }
    let lead = clauses.iter().filter(|(occur, _)| matches!(occur, Occur::Must | Occur::Filter)).map(|(_, node)| node.lead_cost()).min();
    for ((_, node), key) in clauses.iter_mut().zip(keys) {
        let (Some(key), Some(boost)) = (key, constant_score(node)) else {
            continue;
        };
        if let Some(cached) = cache.get(part, key) {
            *node = Node::Same(cached.docs.to_vec(), Some(cached.count), boost);
            continue;
        }
        let cost = match &*node {
            Node::Check(checked, _) => checked.cost(),
            other => other.lead_cost(),
        };
        if !cache.should_cache(key) || cost / SKIP_FACTOR > lead.unwrap_or(cost) {
            continue;
        }
        let found = match &*node {
            Node::Check(checked, boost) => checked.select(*boost, docs),
            Node::Same(docs, count, _) => Selected::Same(docs.clone(), *count),
            _ => continue,
        };
        if let Selected::Same(found, count) = found {
            let count = count.unwrap_or_else(|| window::count(&found));
            cache.put(part, key, Cached { docs: Arc::new(found.clone()), count });
            *node = Node::Same(found, Some(count), boost);
        }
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

    /// Whether a query has been used often enough to cache (`shouldCache`).
    pub fn should_cache(&self, key: &str) -> bool {
        self.inner.lock().is_ok_and(|inner| inner.frequencies.get(key).copied().unwrap_or(0) >= MIN_FREQUENCY)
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
