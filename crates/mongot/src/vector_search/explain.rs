//! The `explain` of a `vectorSearch` command: the plan in the reference's Lucene terms, and for
//! an executed approximate query what happened to traced documents and to each segment
//! (`index/lucene/explain/knn`).

use std::collections::{HashMap, HashSet};

use bson::{Bson, Document, doc};

use crate::engine::vector::{Hit, Search};
use crate::engine::{DocId, Engine};
use crate::query::vector::{Target, VectorQuery};

/// What an explain reports of one query.
pub struct Explained<'a> {
    pub query: &'a VectorQuery,
    pub target: &'a Target,
    pub search: &'a Search<'a>,
    pub engine: &'a Engine,
    /// The documents found; `None` when the query was planned only.
    pub found: Option<&'a [Hit]>,
}

impl Explained<'_> {
    /// The `explain` document of the reply; `millis` is how long the query took.
    pub fn document(&self, millis: f64) -> Document {
        let Some(field) = self.engine.vectors.schema.fields.get(self.target.field) else {
            return Document::new();
        };
        let count = |count: usize| i32::try_from(count).unwrap_or(i32::MAX);
        let lucene = doc! {"totalSegments": count(self.engine.vectors.segments()), "totalDocs": count(usize::try_from(self.engine.num_docs()).unwrap_or(usize::MAX))};
        let mut explain = doc! {
            "query": self.target.plan(field, self.found.map(|_| millis), self.found.map(<[Hit]>::len)),
            "metadata": {"mongotVersion": "1.80.0", "mongotHostName": "mongot-community", "indexName": &self.query.index, "lucene": lucene},
        };
        if let (Some(candidates), Some(None)) = (self.target.candidates, self.query.criteria.candidates) {
            explain.insert("numCandidates", doc! {"mode": "auto", "queryLevelValue": count(candidates)});
        }
        if let (Some(found), Some(_)) = (self.found, self.target.candidates) {
            let positions: HashMap<DocId, usize> = found.iter().enumerate().map(|(position, (_, doc))| (*doc, position)).collect();
            let accepted: HashSet<DocId> = match self.search.filter {
                Some(filter) => filter.clone().run(self.engine).into_iter().map(|(doc, _)| doc).collect(),
                None => self.engine.live_docs().collect(),
            };
            let traced = self.query.criteria.trace.iter().flatten().filter_map(|id| self.trace(id, found, &positions, &accepted));
            explain.insert("vectorTracing", traced.collect::<Vec<Document>>());
            let visited: HashSet<DocId> = positions.keys().copied().collect();
            let stats = Segments { engine: self.engine, candidates: self.target.candidates.unwrap_or_default(), millis };
            explain.insert("luceneVectorSegmentStats", stats.documents(&visited, self.query.has_filter().then_some(&accepted)));
        }
        if !self.engine.vectors.schema.typed_filters {
            let flags = [
                ("enableVectorSearchQueryTimeout", true),
                ("queryOptimizer", self.query.has_filter()),
                ("enableExactVectorSearchBulkScoring", self.target.candidates.is_none()),
            ];
            let flag = |(name, _): &(&str, bool)| doc! {"featureFlag": format!("mongot.featureFlag.{name}"), "evaluationResult": false, "decisiveField": "Fallback"};
            explain.insert("featureFlags", flags.iter().filter(|(_, evaluated)| *evaluated).map(flag).collect::<Vec<_>>());
        }
        explain
    }

    /// What happened to one traced document (`VectorSearchTracingSpec`); nothing for an id
    /// the index does not have.
    fn trace(&self, id: &Bson, found: &[Hit], positions: &HashMap<DocId, usize>, accepted: &HashSet<DocId>) -> Option<Document> {
        let doc = self.engine.doc_of(id)?;
        let mut traced = doc! {"documentId": id.clone()};
        let serial = self.engine.serial_of(doc)?;
        let segment = format!("_{}", self.engine.vectors.segment_of(serial));
        if !self.engine.vectors.has_vector(self.search, serial) {
            traced.extend(doc! {"hasNoVector": true, "visited": false});
            return Some(traced);
        }
        let position = positions.get(&doc).copied();
        let score = position.and_then(|position| found.get(position)).map(|(score, _)| f64::from(*score));
        let drop_reason = match position {
            _ if !accepted.contains(&doc) => Some("Filter"),
            None => Some("NonCompetitiveScore"),
            Some(position) => (position >= self.query.criteria.limit).then_some("LimitCap"),
        };
        traced.insert("visited", drop_reason != Some("Filter"));
        let optional = [
            ("vectorSearchScore", score.map(Bson::from)),
            ("luceneSegment", Some(Bson::from(segment))),
            ("dropReason", drop_reason.map(Bson::from)),
        ];
        traced.extend(optional.into_iter().filter_map(|(key, value)| Some((key.to_owned(), value?))));
        Some(traced)
    }
}

/// What the segments of a vector search did, as Lucene splits the documents into them.
pub struct Segments<'a> {
    pub engine: &'a Engine,
    pub candidates: usize,
    pub millis: f64,
}

impl Segments<'_> {
    /// One entry per segment that has live documents (`VectorSearchSegmentStatsSpec`): `visited`
    /// holds the candidates found, `accepted` what the filter accepts if there is one. A segment
    /// whose filter accepts no more than the candidates is searched exactly, and an approximate
    /// one with a filter visits what it accepts (`AbstractKnnVectorQuery.getLeafResults`).
    pub fn documents(&self, visited: &HashSet<DocId>, accepted: Option<&HashSet<DocId>>) -> Vec<Document> {
        let vectors = &self.engine.vectors;
        let mut counts = vec![(0, 0, 0); vectors.segments()];
        for segment in self.engine.live_roots().map(|serial| vectors.segment_of(serial)) {
            counts.get_mut(segment).into_iter().for_each(|(docs, ..)| *docs += 1);
        }
        for doc in self.engine.live_docs() {
            let segment = self.engine.serial_of(doc).map(|serial| vectors.segment_of(serial));
            if let Some((_, seen, matched)) = segment.and_then(|segment| counts.get_mut(segment)) {
                *seen += i32::from(visited.contains(&doc));
                *matched += i32::from(accepted.is_some_and(|accepted| accepted.contains(&doc)));
            }
        }
        let entry = |(segment, (docs, seen, matched)): (usize, &(i32, i32, i32))| {
            let exact = accepted.is_some() && usize::try_from(*matched).unwrap_or_default() <= self.candidates;
            let (kind, stage) = if exact { ("Exact", "exactStage") } else { ("Approximate", "approximateStage") };
            let mut entry = doc! {"id": format!("_{segment}"), "executionType": kind, "docCount": docs};
            let seen = if accepted.is_some() { *matched } else { *seen };
            if !exact && seen > 0 {
                entry.insert("visitedDocCount", i64::from(seen));
            }
            entry.insert(stage, doc! {"millisElapsed": self.millis});
            if accepted.is_some() {
                entry.insert("filterMatchedDocsCount", matched);
            }
            entry
        };
        counts.iter().enumerate().filter(|(_, (docs, ..))| *docs > 0).map(entry).collect()
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;
    use crate::definition::{IndexKind, parse_stored};
    use crate::engine::vector::Schema;

    /// Ten documents with a vector.
    fn engine() -> Engine {
        let definition = doc! {"fields": [{"type": "vector", "path": "v", "numDimensions": 2, "similarity": "euclidean"}]};
        let schema = Schema::from(&parse_stored(IndexKind::VectorSearch, &definition).unwrap());
        let mut engine = Engine::new("i", &definition).with_vectors(schema);
        let documents: Vec<_> = (0..10).map(|id| doc! {"_id": id, "v": [1.0, f64::from(id)]}).collect();
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        engine
    }

    /// What an entry says: its execution type, documents, visited documents and accepted ones.
    fn entry(entry: &Document) -> (&str, i32, Option<i64>, Option<i32>) {
        let visited = entry.get_i64("visitedDocCount").ok();
        (entry.get_str("executionType").unwrap(), entry.get_i32("docCount").unwrap(), visited, entry.get_i32("filterMatchedDocsCount").ok())
    }

    // Checked against the reference.
    #[rstest::rstest]
    #[case::without_a_filter(None)]
    #[case::with_a_filter_of_few_documents(Some(2))]
    #[case::with_a_filter_of_many_documents(Some(9))]
    fn a_segment_is_searched_exactly_when_its_filter_accepts_no_more_than_the_candidates(#[case] accepted: Option<usize>) {
        let (engine, candidates) = (engine(), 1);
        let docs: Vec<DocId> = engine.live_docs().collect();
        let accepted: Option<HashSet<DocId>> = accepted.map(|count| docs.iter().take(count).copied().collect());
        let entries = Segments { engine: &engine, candidates, millis: 0.0 }.documents(&docs.iter().copied().collect(), accepted.as_ref());
        let entries: Vec<_> = entries.iter().map(entry).collect();
        assert_eq!(entries.iter().map(|(_, docs, ..)| docs).sum::<i32>(), 10);
        for (kind, docs, visited, matched) in entries {
            let expected = match matched {
                None => ("Approximate", docs, Some(i64::from(docs)), None),
                Some(matched) if usize::try_from(matched).unwrap() <= candidates => ("Exact", docs, None, Some(matched)),
                Some(matched) => ("Approximate", docs, Some(i64::from(matched)), Some(matched)),
            };
            assert_eq!((kind, docs, visited, matched), expected);
        }
    }
}
