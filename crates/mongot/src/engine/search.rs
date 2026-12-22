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

use super::load::Running;
use super::node::Node;
use super::node::{ANY, Hits};
use super::plan::{self, plan};
use super::segment::Part;
use super::window::{Mask, WINDOW, at, bit_set, combine, count, insert, narrow, slots, window_of};
use super::{DocId, Engine, Matches, Query};
use crate::stop;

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
        let mut best = BinaryHeap::with_capacity(limit.min(WINDOW));
        let (mut total, mut found) = (0, Hits::default());
        for (part, mut node) in engine.parts.iter().zip(plan(engine, &self.rewrite(), 1.0)) {
            // Every matching document of such a segment is a hit, so they need not be visited.
            let known = node.count().filter(|_| scope.is_none() && part.deletions == 0 && part.segment.embedded.is_empty());
            total += known.unwrap_or_default();
            for (window, live) in live(part, scope).take_while(|_| !stop::requested()) {
                let full = best.len() >= limit;
                let floor = best.peek().filter(|_| full).map_or(ANY, |Reverse((Score(score), _))| f64::from(*score));
                if limit == 0 || node.bound(window) <= floor {
                    if known.is_none() && total < enough {
                        total += count(&node.docs(window, &live));
                    }
                    continue;
                }
                if known.is_none() && total < enough {
                    node.hits(window, &live, floor, &mut found);
                    total += count(&found.docs);
                } else {
                    node.best(window, &live, floor, &mut found);
                }
                let first = part.base + narrow(window * WINDOW);
                for slot in slots(&found.scored).filter(|slot| f64::from(found.score(*slot)) > floor) {
                    let hit = Reverse((Score(found.score(slot)), Reverse(first + narrow(slot))));
                    if after.is_some_and(|(score, doc)| hit.0 >= (Score(score), Reverse(doc))) {
                        continue;
                    }
                    if best.len() < limit {
                        best.push(hit);
                    } else if best.peek().is_some_and(|worst| hit.0 > worst.0)
                        && let Some(mut worst) = best.peek_mut()
                    {
                        *worst = hit;
                    }
                }
            }
        }
        let hits = best.into_sorted_vec().into_iter().map(|Reverse((Score(score), Reverse(doc)))| (doc, score));
        Top { hits: hits.collect(), count: total }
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
    let segment = &part.segment;
    let wanted = match scope {
        None => Cow::Borrowed(&segment.roots),
        Some(scope) => {
            let mut inside = bit_set(segment.len());
            let embedded = segment.embedded.iter().filter(|(doc, embedded)| *embedded.path == *scope && part.is_live(**doc));
            embedded.for_each(|(doc, _)| insert(&mut inside, at(*doc)));
            Cow::Owned(inside)
        }
    };
    (0..segment.len().div_ceil(WINDOW)).map(move |window| {
        let mut live = window_of(&wanted, window);
        // Only root documents are marked as deleted.
        combine(&mut live, &window_of(&part.deleted, window), |wanted, deleted| wanted & !deleted);
        (window, live)
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use bson::doc;

    use super::*;
    use crate::engine::FieldName;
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
}
