//! Evaluates a query: the same formulas as Lucene in the same float and double arithmetic, so
//! that scores are equal bit for bit.
//!
//! A query is planned once into a tree of nodes per segment (`plan.rs`). A node answers
//! for one window of 4096 documents at a time, which documents match and what they score
//! (`node.rs`). With only the best
//! hits wanted, documents and whole windows that cannot be among them are not scored; they are
//! still counted.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

use rayon::prelude::*;

use super::load::{self, Running};
use super::node::Node;
use super::node::{ANY, Hits};
use super::plan::{self, plan};
use super::segment::Part;
use super::window::{EMPTY, Mask, WINDOW, at, bit_set, combine_window, count, insert, narrow, slots};
use super::{DocId, Engine, Matches, Query};
use crate::stop;

#[cfg(test)]
thread_local! {
    /// How often searches on this thread spread their segments over many threads.
    static SPREADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The best matches of a query, and how many there are.
#[derive(Debug, PartialEq)]
pub struct Top {
    /// Best score first; equal scores in document order.
    pub hits: Matches,
    /// The number of all matching documents.
    pub count: usize,
}

impl Query {
    /// Every matching live root document in document order, with its score.
    pub fn run(self, engine: &Engine) -> Matches {
        self.run_in(engine, None)
    }

    /// The same for the documents embedded at `scope`, when there is one.
    pub fn run_in(self, engine: &Engine, scope: Option<&str>) -> Matches {
        let _running = Running::start();
        let (mut matches, mut found) = (Matches::new(), Hits::default());
        for (part, mut node) in engine.parts.iter().zip(plan(engine, &self.rewrite(), 1.0)) {
            for (window, live) in live(part, scope).take_while(|_| !stop::requested()) {
                let first = part.base + narrow(window * WINDOW);
                node.hits(window, &live, ANY, &mut found);
                matches.extend(slots(&found.docs).map(|slot| (first + narrow(slot), found.score(slot))));
            }
        }
        matches
    }

    /// Every match, root and embedded, live and deleted documents alike.
    pub fn everywhere(&self, engine: &Engine) -> Matches {
        everywhere(engine, plan(engine, self, 1.0))
    }

    /// How often each document has the phrase or the spans that the query is.
    pub fn frequencies(&self, engine: &Engine) -> Matches {
        everywhere(engine, plan::frequencies(engine, self))
    }

    /// The matching live documents of each segment, as a bit set.
    pub fn masks(self, engine: &Engine) -> Vec<Vec<u64>> {
        let query = self.rewrite();
        let nodes = engine.parts.iter().zip(plan(engine, &query, 1.0));
        nodes.map(|(part, node)| live(part, None).flat_map(|(window, live)| node.docs(window, &live)).collect()).collect()
    }

    /// The `limit` best matches of live root documents, or of those embedded at `scope`.
    /// Only the hits that come after the one that `after` names are wanted. Matches are counted
    /// until there are `enough`; the windows that cannot hold a hit are then not visited.
    pub fn top(self, engine: &Engine, scope: Option<&str>, after: Option<(f32, DocId)>, limit: usize, enough: usize) -> Top {
        let _running = Running::start();
        // Only while no other search runs: each segment on its own scores more than all after one
        // another, which costs the throughput of many searches.
        let alone = crate::metrics::server::SERVER.running.get() <= 1.0;
        self.top_on(engine, Wanted { scope, after, limit, enough }, alone)
    }

    /// [`Query::top`], with the segments on many threads when `parallel` and they search for
    /// their matches.
    fn top_on(self, engine: &Engine, wanted: Wanted<'_>, parallel: bool) -> Top {
        let query = self.rewrite();
        let nodes = plan(engine, &query, 1.0);
        // A node that knows its matches without looking for them, a single term or a set, finds
        // its best hits fast with the bounds of the windows: waking the threads would take longer.
        let spread = parallel && engine.parts.len() > 1 && nodes.iter().any(|node| node.count().is_none());
        #[cfg(test)]
        SPREADS.with(|spreads| spreads.set(spreads.get() + usize::from(spread)));
        let parts = engine.parts.iter().zip(nodes);
        let (best, total) = if spread {
            // Each segment keeps its own best hits, among which are the best of all, and counts
            // until it has `enough`. The count shown is capped at `enough`: together they reach
            // it exactly when one thread would, and below it each counted every match.
            let stop = stop::current();
            let one = |(part, node)| {
                stop::carried(stop.clone(), || {
                    let (mut best, mut total) = (BinaryHeap::new(), 0);
                    wanted.search(part, node, &mut best, &mut total, &mut Hits::default());
                    (best, total)
                })
            };
            let parts: Vec<_> = parts.collect();
            let tops: Vec<_> = load::segments(|| parts.into_par_iter().map(one).collect());
            let total = tops.iter().map(|(_, total)| total).sum();
            let mut best = BinaryHeap::with_capacity(wanted.limit.min(WINDOW));
            tops.into_iter().flat_map(|(hits, _)| hits).for_each(|hit| keep(&mut best, hit, wanted.limit));
            (best, total)
        } else {
            let (mut best, mut total, mut found) = (BinaryHeap::with_capacity(wanted.limit.min(WINDOW)), 0, Hits::default());
            parts.for_each(|(part, node)| wanted.search(part, node, &mut best, &mut total, &mut found));
            (best, total)
        };
        let hits = best.into_sorted_vec().into_iter().map(|Reverse((Score(score), Reverse(doc)))| (doc, score));
        Top { hits: hits.collect(), count: total }
    }
}

/// What [`Query::top`] wants.
#[derive(Clone, Copy)]
struct Wanted<'a> {
    scope: Option<&'a str>,
    after: Option<(f32, DocId)>,
    limit: usize,
    enough: usize,
}

/// A hit in the order of hits: the higher score, then the lower document.
type Ranked = Reverse<(Score, Reverse<DocId>)>;

impl Wanted<'_> {
    /// Adds the best hits of a segment to `best` and its matches to `total`, as far as needed.
    /// `found` is room for the hits of a window, which the segments share.
    fn search(&self, part: &Part, mut node: Node<'_>, best: &mut BinaryHeap<Ranked>, total: &mut usize, found: &mut Hits) {
        let Self { scope, after, limit, enough } = *self;
        // Every matching document of such a segment is a hit, so they need not be visited.
        let known = node.count().filter(|_| scope.is_none() && part.deletions == 0 && part.segment.embedded.is_empty());
        *total += known.unwrap_or_default();
        let (windows, mut live) = (Live::new(part, scope), EMPTY);
        for window in (0..windows.windows()).take_while(|_| !stop::requested()) {
            windows.fill(window, &mut live);
            let full = best.len() >= limit;
            let floor = best.peek().filter(|_| full).map_or(ANY, |Reverse((Score(score), _))| f64::from(*score));
            if limit == 0 || node.bound(window) <= floor {
                if known.is_none() && *total < enough {
                    *total += count(&node.docs(window, &live));
                }
                continue;
            }
            if known.is_none() && *total < enough {
                node.hits(window, &live, floor, found);
                *total += count(&found.docs);
            } else {
                node.best(window, &live, floor, found);
            }
            let first = part.base + narrow(window * WINDOW);
            for slot in slots(&found.scored).filter(|slot| f64::from(found.score(*slot)) > floor) {
                let hit = Reverse((Score(found.score(slot)), Reverse(first + narrow(slot))));
                if after.is_none_or(|(score, doc)| hit.0 < (Score(score), Reverse(doc))) {
                    keep(best, hit, limit);
                }
            }
        }
    }
}

/// Keeps `hit` among the `limit` best.
fn keep(best: &mut BinaryHeap<Ranked>, hit: Ranked, limit: usize) {
    if best.len() < limit {
        best.push(hit);
    } else if best.peek().is_some_and(|worst| hit.0 > worst.0)
        && let Some(mut worst) = best.peek_mut()
    {
        *worst = hit;
    }
}

/// A score in the order of scores, in which the two zeros are equal.
struct Score(f32);

impl PartialEq for Score {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Score {}

impl Ord for Score {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.0 + 0.0).total_cmp(&(other.0 + 0.0))
    }
}

impl PartialOrd for Score {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn everywhere(engine: &Engine, nodes: Vec<Node<'_>>) -> Matches {
    let of_part = |(part, node): (&Part, Node<'_>)| {
        let base = part.base;
        node.all(part.segment.len()).into_iter().map(move |(doc, score)| (base + doc, score))
    };
    engine.parts.iter().zip(nodes).flat_map(of_part).collect()
}

/// The windows of a segment, each with the live root documents, or those embedded at `scope`.
pub(super) fn live(part: &Part, scope: Option<&str>) -> impl Iterator<Item = (usize, Mask)> {
    let live = Live::new(part, scope);
    (0..live.windows()).map(move |window| {
        let mut docs = EMPTY;
        live.fill(window, &mut docs);
        (window, docs)
    })
}

/// The live root documents of a segment, or those embedded at `scope`, window by window.
struct Live<'a> {
    wanted: Cow<'a, [u64]>,
    /// The deleted root documents, if there are any.
    deleted: Option<&'a [u64]>,
    len: usize,
}

impl<'a> Live<'a> {
    fn new(part: &'a Part, scope: Option<&str>) -> Self {
        let segment = &part.segment;
        let wanted = match scope {
            None => Cow::Borrowed(segment.roots.as_slice()),
            Some(scope) => {
                let mut inside = bit_set(segment.len());
                let embedded = segment.embedded.iter().filter(|(doc, embedded)| *embedded.path == *scope && part.is_live(**doc));
                embedded.for_each(|(doc, _)| insert(&mut inside, at(*doc)));
                Cow::Owned(inside)
            }
        };
        Self { wanted, deleted: (part.deletions > 0).then_some(part.deleted.as_slice()), len: segment.len() }
    }

    fn windows(&self) -> usize {
        self.len.div_ceil(WINDOW)
    }

    /// Puts the documents of a window in `docs`, in place of what it had. Only root documents are
    /// marked as deleted.
    fn fill(&self, window: usize, docs: &mut Mask) {
        combine_window(docs, &self.wanted, window, |_, wanted| wanted);
        if let Some(deleted) = self.deleted {
            combine_window(docs, deleted, window, |wanted, deleted| wanted & !deleted);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use bson::doc;

    use super::*;
    use crate::engine::{FieldName, Occur};
    use crate::stop::{Reason, Stop};

    /// The hits of the query for `word` in many documents, as far as it got with `cancelled` set.
    fn hits_with(cancelled: bool, ranked: bool) -> (usize, Result<(), Reason>) {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        (0..3 * WINDOW).for_each(|id| engine.upsert(&doc! {"_id": i64::try_from(id).unwrap(), "title": "word"}));
        let query = Query::term(&FieldName::path("title"), "word");
        let mut hits = 0;
        let stop = Stop::new(Arc::new(AtomicBool::new(cancelled)), None);
        let stopped = stop::within(stop, || {
            hits = if ranked { query.top(&engine, None, None, 5 * WINDOW, usize::MAX).hits.len() } else { query.run(&engine).len() };
        });
        (hits, stopped)
    }

    #[rstest::rstest]
    #[case::all_matches(false)]
    #[case::best_matches(true)]
    fn a_query_whose_stream_is_cancelled_visits_no_documents(#[case] ranked: bool) {
        assert_eq!(hits_with(false, ranked), (3 * WINDOW, Ok(())));
        assert_eq!(hits_with(true, ranked), (0, Err(Reason::Cancelled)));
    }

    /// Four segments of different sizes, with few distinct lengths and counts, so that many
    /// scores tie across segments.
    fn segments() -> Engine {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let documents: Vec<_> = (0..12_000_i64)
            .map(|id| {
                let body = ["a", "b a", "c b", "a a c", "b"][usize::try_from(id % 5 + id % 3).unwrap() % 5];
                doc! {"_id": id, "body": body}
            })
            .collect();
        let segments = [0..2000, 2000..9000, 9000..9100, 9100..12_000].map(|range| engine.analyze(&documents[range])).into();
        engine.merge(segments);
        engine
    }

    fn should(words: &[&str]) -> Query {
        Query::Boolean(words.iter().map(|word| (Occur::Should, Query::term(&FieldName::path("body"), word))).collect())
    }

    /// The best hits of the segments on many threads are those of one thread, ties included, and
    /// so is the count up to `enough`.
    #[rstest::rstest]
    fn the_segments_on_many_threads_find_what_one_thread_finds(
        #[values(vec!["a"], vec!["b"], vec!["a", "c"])] words: Vec<&str>,
        #[values(0, 1, 10, 10_000)] limit: usize,
        #[values(1, 500, usize::MAX)] enough: usize,
        #[values(None, Some((1.0, 3000)))] after: Option<(f32, DocId)>,
    ) {
        let (engine, query) = (segments(), should(&words));
        let wanted = Wanted { scope: None, after, limit, enough };
        let (many, one) = (query.clone().top_on(&engine, wanted, true), query.top_on(&engine, wanted, false));
        assert_eq!(many.hits, one.hits);
        assert_eq!(many.count.min(enough), one.count.min(enough));
    }

    /// A search for one term stays on its thread even when it runs alone, and a search for more
    /// terms spreads.
    #[rstest::rstest]
    #[case::one_term(vec!["a"], 0)]
    #[case::two_terms(vec!["a", "c"], 1)]
    fn only_a_search_that_looks_for_its_matches_spreads_its_segments(#[case] words: Vec<&str>, #[case] spreads: usize) {
        let (engine, query) = (segments(), should(&words));
        let before = SPREADS.with(std::cell::Cell::get);
        query.top_on(&engine, Wanted { scope: None, after: None, limit: 10, enough: usize::MAX }, true);
        assert_eq!(SPREADS.with(std::cell::Cell::get) - before, spreads);
    }

    /// When one thread reaches `enough` in the second segment and counts no further, the
    /// segments on many threads count to `enough` too.
    #[rstest::rstest]
    #[case::two_words(vec!["a", "c"])]
    #[case::other_words(vec!["b", "c"])]
    fn the_segments_on_many_threads_count_to_where_one_thread_stops(#[case] words: Vec<&str>, #[values(0, 10)] limit: usize) {
        let (engine, query) = (segments(), should(&words));
        let counts: Vec<usize> = query.clone().masks(&engine).iter().map(|docs| count(docs)).collect();
        let enough = counts[0] + counts[1] / 2;
        let wanted = Wanted { scope: None, after: None, limit, enough };
        let (many, one) = (query.clone().top_on(&engine, wanted, true), query.clone().top_on(&engine, wanted, false));
        assert!(one.count >= enough && one.count < counts.iter().sum(), "one thread stops counting in the second segment");
        assert_eq!((many.count.min(enough), many.hits), (one.count.min(enough), one.hits));
    }
}
