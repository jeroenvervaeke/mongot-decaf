//! The matches of a query without their scores, and the scores of a few of them afterwards. A
//! sort that does not use the score collects so in Lucene (`TopFieldCollector` without scores)
//! and fills in the scores of the hits it keeps (`TopFieldCollector.populateScores`, called by
//! mongot's `AbstractLuceneSearchManager.java:66-76`).

use super::load::Running;
use super::node::{ANY, Hits};
use super::plan::plan;
use super::search::live;
use super::window::{EMPTY, WINDOW, at, combine, contains, count, insert, is_empty, narrow, slots};
use super::{DocId, Engine, Matches, Query};
use crate::stop;

/// The matching documents, as a bit set per segment.
#[derive(Debug, Default)]
pub struct Found {
    /// Per segment its first document and its matches.
    parts: Vec<(DocId, Vec<u64>)>,
    count: usize,
}

impl Found {
    /// The number of matches.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Whether a document matches.
    pub fn contains(&self, doc: DocId) -> bool {
        let part = self.parts.partition_point(|(base, _)| *base <= doc).checked_sub(1);
        part.and_then(|part| self.parts.get(part)).is_some_and(|(base, docs)| contains(docs, at(doc - base)))
    }

    /// The matches in document order.
    pub fn docs(&self) -> impl Iterator<Item = DocId> + Clone + '_ {
        self.parts().flat_map(|(_, docs)| docs)
    }

    /// Per segment its first document and its matches in document order.
    pub fn parts(&self) -> impl Iterator<Item = (DocId, impl Iterator<Item = DocId> + Clone + '_)> + Clone + '_ {
        self.parts.iter().map(|(base, docs)| (*base, slots(docs).map(move |slot| base + narrow(slot))))
    }
}

impl Query {
    /// The matching live root documents, or those embedded at `scope`, as [`Query::run_in`] finds
    /// them but without scoring them.
    pub fn found_in(self, engine: &Engine, scope: Option<&str>) -> Found {
        let _running = Running::start();
        let mut found = Found::default();
        for (part, node) in engine.parts.iter().zip(plan(engine, &self.rewrite(), 1.0)) {
            let mut docs = Vec::with_capacity(part.segment.len().div_ceil(64));
            for (window, live) in live(part, scope).take_while(|_| !stop::requested()) {
                let matching = node.docs(window, &live);
                found.count += count(&matching);
                docs.extend(matching);
            }
            found.parts.push((part.base, docs));
        }
        found
    }

    /// The matches among `docs`, which are in document order, with the scores that
    /// [`Query::run_in`] gives them.
    pub fn scores_in(self, engine: &Engine, scope: Option<&str>, docs: &[DocId]) -> Matches {
        let _running = Running::start();
        let (mut scores, mut hits) = (Matches::with_capacity(docs.len()), Hits::default());
        let mut docs = docs.iter().copied().peekable();
        for (part, mut node) in engine.parts.iter().zip(plan(engine, &self.rewrite(), 1.0)) {
            let end = part.base + narrow(part.segment.len());
            for (window, live) in live(part, scope) {
                let first = part.base + narrow(window * WINDOW);
                let mut wanted = EMPTY;
                while let Some(doc) = docs.next_if(|doc| *doc < end.min(first + narrow(WINDOW))) {
                    doc.checked_sub(first).into_iter().for_each(|slot| insert(&mut wanted, at(slot)));
                }
                combine(&mut wanted, &live, |wanted, live| wanted & live);
                if !is_empty(&wanted) {
                    node.hits(window, &wanted, ANY, &mut hits);
                    scores.extend(slots(&hits.docs).map(|slot| (first + narrow(slot), hits.score(slot))));
                }
            }
        }
        scores
    }
}

#[cfg(test)]
mod tests;
