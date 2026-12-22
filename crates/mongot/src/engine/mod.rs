//! The index of one generation: documents in, ranked hits out. It lives in memory.
//!
//! Operators build a [`Query`] from the dictionary and the mappings, and the query scores the
//! documents as Lucene would.

mod automaton;
pub mod bm25;
mod cache;
mod field;
mod found;
mod fuzzy;
mod graph;
mod ids;
mod inspect;
mod kept;
pub mod load;
mod mappings;
mod merge;
mod names;
pub use names::unembedded_name;
mod node;
mod norms;
mod numbers;
mod order;
pub mod pages;
mod pattern;
mod phrase;
mod plan;
mod positions;
mod query;
mod queue;
#[cfg(test)]
mod reference;
mod rewrite;
mod saved;
mod scorer;
mod search;
mod segment;
mod sloppy;
pub mod sources;
mod span;
pub mod stable_tfl;
pub mod stored_source;
mod synonyms;
mod typed;
pub mod vector;
mod window;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError, RwLock};

use serde::{Deserialize, Serialize};

use bson::{Bson, Document};
use rayon::prelude::*;

use crate::analysis::{Analyzer, Autocomplete};
pub use automaton::Automaton;
pub use found::Found;
pub use fuzzy::{automaton_query, fuzzy_query};
pub use graph::ANY;
pub use inspect::Statistics;
use mappings::Definition;
pub use mappings::{FieldType, IndexOptions, Similarity, SynonymSource, leaves};
pub use pattern::{Size, TermPattern};
pub use query::{
    Aggregate, Approximate, DocFreq, Knn, Label, Leaf, MAX_CLAUSES, MultiTerm, Occur, OrElse, Query, Wrapper, max_clauses, scored_as,
};
pub use queue::Queue;
#[cfg(test)]
pub use saved::SYNCED;
pub use saved::{Files, Saved};
pub use scorer::{Bulk, Collection, Scores};
use segment::{Id, Part};
pub use segment::{Segment, id_key};
use sources::Sources;
pub use span::{Span, unordered};
pub use synonyms::{Stretch, SynonymMapping, Synonyms};
pub use typed::{Expression, GeoPoint, Geometry, Kind, NEAR, Near, Predicate, Reader, Region, Relation, Value, double_key, mql_order};
use vector::{Schema, Serial, VectorIndex};

/// A position in the document list. A changed document gets a new one, as in Lucene.
pub type DocId = u32;

/// The documents an operator matched, ordered by document, each with its score.
pub type Matches = Vec<(DocId, f32)>;

/// An indexed string field: a document path, or one of its `multi` variants.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FieldName {
    /// Shared, because every term of a query names its field.
    pub path: Arc<str>,
    pub multi: Option<String>,
}

impl FieldName {
    pub fn path(path: &str) -> Self {
        Self { path: path.into(), multi: None }
    }

    /// The grams of a path indexed as `autocomplete`: a field of its own next to the string
    /// field of the path, under a name no `multi` can have.
    pub fn autocomplete(path: &str) -> Self {
        Self { path: path.into(), multi: Some("$type:autocomplete".to_owned()) }
    }
}

impl std::fmt::Display for FieldName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.multi {
            Some(multi) => write!(f, "{} (multi: {multi})", self.path),
            None => f.write_str(&self.path),
        }
    }
}

/// The documents that are analyzed together on one thread.
const DOCUMENTS_PER_SEGMENT: usize = 500;

/// An inverted index over the string fields of a collection, columns of its other values and its
/// vectors.
#[derive(Debug, Default)]
pub struct Engine {
    /// The name of the index, for error texts.
    pub name: String,
    definition: Arc<Definition>,
    /// Why the definition cannot be built into an index, if it cannot.
    pub problem: Option<String>,
    /// The segments in the order of their documents.
    parts: Vec<Part>,
    /// The synonym mappings by name.
    pub synonyms: BTreeMap<String, Synonyms>,
    /// The vectors of the documents.
    pub vectors: VectorIndex,
    /// The number the next document version gets.
    next_serial: Serial,
}

/// Documents that were read for an index and are ready to be added to it.
pub struct Analyzed {
    segment: Segment,
    /// The vectors of the documents, which are numbered as in the segment.
    vectors: VectorIndex,
    /// How many of the documents have a vector.
    pub with_vectors: usize,
}

/// Adds analyzed documents to the index in `engine`, in order, each replacing an earlier one with
/// the same `_id`. The lock is taken once per segment, so a query that waits for it waits a
/// millisecond.
pub fn add(engine: &RwLock<Engine>, analyzed: Vec<Analyzed>) {
    for analyzed in analyzed {
        engine.write().unwrap_or_else(PoisonError::into_inner).append(analyzed);
    }
}

/// Removes the documents with these `_id`s from the index in `engine`.
pub fn delete(engine: &RwLock<Engine>, ids: &[&Bson]) {
    for ids in ids.chunks(DOCUMENTS_PER_SEGMENT) {
        let mut engine = engine.write().unwrap_or_else(PoisonError::into_inner);
        ids.iter().for_each(|id| engine.delete(id));
    }
}

/// Merges segments of the index in `engine` until it has few, and brings the graphs of its
/// vectors up to date. Changes and queries go on meanwhile; only one thread at a time may do this
/// for an index.
#[cfg(test)]
pub fn compact(engine: &RwLock<Engine>) {
    compact_within(engine, |_| true);
}

/// Compacts as `compact` does, but starts only the merges for which `has_room` says there is
/// memory. It is given the share of the documents of the index that a merge rewrites, because a
/// merge holds its sources and its result at once.
pub fn compact_within(engine: &RwLock<Engine>, has_room: impl Fn(f64) -> bool) {
    let read = || engine.read().unwrap_or_else(PoisonError::into_inner);
    let write = || engine.write().unwrap_or_else(PoisonError::into_inner);
    loop {
        let merge = read().next_merge().filter(|merge| has_room(merge.share()));
        if let Some(merge) = merge {
            let merged = load::indexing(|| merge.run());
            let replaced = write().install(merged);
            drop(replaced);
            continue;
        }
        let vectors = read().vectors.clone();
        let Some(mut upkeep) = load::building(|| vectors.upkeep()) else {
            return;
        };
        drop(vectors);
        // What changed during the work is taken over twice, so that little is left for the lock.
        let vectors = read().vectors.clone();
        vectors.follow(&mut upkeep);
        drop(vectors);
        let replaced = write().vectors.install(upkeep);
        drop(replaced);
    }
}

impl Engine {
    /// An empty index named `name` for a user definition. A definition with a problem indexes
    /// nothing.
    pub fn new(name: &str, definition: &Document) -> Self {
        let model = Definition::new(definition);
        let problem = model.as_ref().err().cloned();
        Self { name: name.to_owned(), problem, definition: Arc::new(model.unwrap_or_default()), ..Self::default() }
    }

    /// Also indexes the vectors that `schema` names.
    pub fn with_vectors(self, schema: Schema) -> Self {
        Self { vectors: VectorIndex::new(Arc::new(schema)), ..self }
    }

    /// The index as it is now. It is cheap and does not see later changes, so it is how a query
    /// keeps its view.
    pub fn snapshot(&self) -> Self {
        Self {
            name: self.name.clone(),
            definition: self.definition.clone(),
            problem: self.problem.clone(),
            parts: self.parts.clone(),
            synonyms: self.synonyms.clone(),
            vectors: self.vectors.clone(),
            next_serial: self.next_serial,
        }
    }

    pub fn num_docs(&self) -> u64 {
        let live = |part: &Part| window::count(&part.segment.roots) - part.deletions;
        u64::try_from(self.parts.iter().map(live).sum::<usize>()).unwrap_or(u64::MAX)
    }

    /// The root documents, with the deleted ones that are not merged away unless `live`: Lucene's
    /// document count of the embedded root field, or its count of live ones
    /// (`LuceneSearchIndexReader.getNumEmbeddedRootDocuments`).
    pub fn roots(&self, live: bool) -> usize {
        let count = |part: &Part| window::count(&part.segment.roots) - if live { part.deletions } else { 0 };
        self.parts.iter().map(count).sum()
    }

    /// How many segments there are, and how many documents are in them, deleted ones included.
    pub fn segments(&self) -> (usize, usize) {
        (self.parts.len(), self.parts.iter().map(|part| part.segment.len()).sum())
    }

    /// Adds one document, replacing an earlier one with the same `_id`.
    #[cfg(test)]
    pub fn upsert(&mut self, document: &Document) {
        let read = self.read(&[document], |_| ());
        read.into_iter().for_each(|(analyzed, _)| self.append(analyzed));
        while let Some(merge) = self.next_merge() {
            self.install(merge.run());
        }
    }

    /// Reads documents on many threads, in order, for [`add`]. `encode` is also run for each.
    pub fn read<T: Send>(&self, documents: &[&Document], encode: impl Fn(&Document) -> T + Sync) -> Vec<(Analyzed, Vec<T>)> {
        let chunks = documents.par_chunks(load::per_segment(DOCUMENTS_PER_SEGMENT));
        let stop = crate::stop::current();
        let read = |documents: &[&Document]| {
            crate::stop::carried(stop.clone(), || {
                let ordered = self.definition.ordered(documents.iter().copied());
                let mut segment = Segment::new(&self.definition, ordered.iter().copied());
                let (mut rows, mut stored) = (Vec::new(), Sources::default());
                // A search index keeps its own sources, also when its definition stores source.
                let stores_source = !self.definition.is_search() && self.vectors.schema.stores_source();
                for (doc, row) in
                    window::slots(&segment.roots.clone()).zip(ordered.iter().filter_map(|document| self.vectors.schema.read(document)))
                {
                    if stores_source {
                        (stored.starts().len()..doc).for_each(|_| stored.push(&[]));
                        stored.push(&row.stored.map(|own| bson::serialize_to_vec(&own).unwrap_or_default()).unwrap_or_default());
                    }
                    rows.push((Serial::from(window::narrow(doc)), row.vectors));
                }
                if stores_source {
                    (stored.starts().len()..segment.len()).for_each(|_| stored.push(&[]));
                    stored.finish();
                    segment.sources = stored;
                }
                let with_vectors = ordered.iter().map(|document| self.vectors.schema.documents_with_vectors(document)).sum();
                let mut vectors = VectorIndex::new(self.vectors.schema.clone());
                vectors.add(rows);
                (Analyzed { segment, vectors, with_vectors }, documents.iter().copied().map(&encode).collect())
            })
        };
        load::indexing(|| chunks.map(read).collect())
    }

    /// How many fields of the index the document has a value for.
    pub fn indexed_fields(&self, document: &Document) -> usize {
        let paths: BTreeSet<String> = leaves(document).into_iter().map(|(path, _)| path).collect();
        paths.iter().filter(|path| !self.definition.types(path).is_empty()).count()
    }

    /// Indexes documents into a segment, which [`Engine::merge`] adds to the index.
    #[cfg(test)]
    pub fn analyze<'a>(&self, documents: impl IntoIterator<Item = &'a Document>) -> Segment {
        Segment::new(&self.definition, self.definition.ordered(documents))
    }

    /// Adds the documents of segments in order, each replacing an earlier one with the same `_id`.
    #[cfg(test)]
    pub fn merge(&mut self, segments: Vec<Segment>) {
        segments.into_iter().for_each(|segment| self.append(Analyzed { segment, vectors: VectorIndex::default(), with_vectors: 0 }));
    }

    /// Adds analyzed documents, each replacing an earlier one with the same `_id`.
    pub fn append(&mut self, Analyzed { mut segment, vectors, .. }: Analyzed) {
        if segment.len() == 0 {
            return;
        }
        let first = self.next_serial;
        segment.serials = (first..).take(segment.len()).collect();
        self.next_serial = segment.serials.last().map_or(first, |last| last + 1);
        self.vectors.append(&vectors, first);
        let mut part = Part::new(segment);
        let mut deleted = Vec::new();
        for (doc, key) in (0..).zip(part.segment.clone().ids.keys()) {
            if let Some(id) = key.map(|key| Id::of_key(key.to_vec())) {
                self.parts.iter_mut().for_each(|earlier| deleted.extend(earlier.delete_id(&id)));
                let same = part.segment.clone();
                for other in same.with_id(&id).filter(|other| *other < doc) {
                    part.delete(other);
                    deleted.extend(same.serials.get(window::at(other)));
                }
            }
        }
        self.parts.push(part);
        self.drop_deleted();
        self.forget_vectors(deleted);
    }

    /// Marks the document deleted. Its postings stay and still count in the statistics, as a
    /// deleted document does in Lucene until its segment is merged.
    pub fn delete(&mut self, id: &Bson) {
        let id = Id::new(id);
        let deleted = self.parts.iter_mut().flat_map(|part| part.delete_id(&id)).collect();
        self.drop_deleted();
        self.forget_vectors(deleted);
    }

    fn forget_vectors(&mut self, mut deleted: Vec<Serial>) {
        deleted.sort_unstable();
        deleted.dedup();
        deleted.into_iter().for_each(|serial| self.vectors.delete(serial));
    }

    /// Whether [`compact`] has work to do.
    pub fn needs_compaction(&self) -> bool {
        self.next_merge().is_some() || self.vectors.needs_upkeep()
    }

    /// Takes out the segments without live documents, and with them their part in the statistics, as
    /// Lucene does when it applies deletes (`IndexWriter.dropDeletedSegment`).
    fn drop_deleted(&mut self) {
        self.parts.retain(|part| !part.is_deleted());
        self.number_parts();
    }

    fn number_parts(&mut self) {
        let mut next = 0;
        for part in &mut self.parts {
            part.base = next;
            next += window::narrow(part.segment.len());
        }
    }

    /// The `_id` of a live document.
    pub fn id_of(&self, doc: DocId) -> Option<Bson> {
        let (part, own) = self.part(doc)?;
        let own = window::at(own);
        part.segment.ids.get(own).filter(|_| !window::contains(&part.deleted, own))
    }

    /// The part a document is in, and its number there.
    fn part(&self, doc: DocId) -> Option<(&Part, DocId)> {
        let part = self.parts.get(self.parts.partition_point(|part| part.base <= doc).checked_sub(1)?)?;
        Some((part, doc - part.base))
    }

    /// The live document with this `_id`.
    pub fn doc_of(&self, id: &Bson) -> Option<DocId> {
        let id = Id::new(id);
        self.parts.iter().find_map(|part| Some(part.base + part.segment.with_id(&id).find(|doc| part.is_live(*doc))?))
    }

    /// The analyzer for queries on `field` from the documents embedded at `scope`, or from root
    /// documents, and what the field stores per term. A path the definition does not map there is
    /// searched with the default analyzer; an unknown `multi` is an error.
    pub fn search_field(&self, field: &FieldName, scope: Option<&str>) -> Result<(Analyzer, IndexOptions), String> {
        let base = self.definition.string(&field.path).filter(|_| self.embedded_root(&field.path) == scope);
        let mapping = match &field.multi {
            Some(multi) => {
                let found = base.and_then(|base| base.multi.get(multi));
                Some(found.ok_or_else(|| format!("{field} not found in index: {}", self.name))?)
            }
            None => base,
        };
        let options = mapping.map(|mapping| mapping.index_options);
        Ok((self.definition.search_analyzer(mapping), options.unwrap_or_default()))
    }

    /// How the definition indexes `path` for autocompletion, if it does.
    pub fn autocomplete(&self, path: &str) -> Option<&Autocomplete> {
        self.definition.autocomplete(path)
    }

    /// Whether the definition indexes the elements at `path` as documents of their own.
    pub fn is_embedded(&self, path: &str) -> bool {
        self.definition.is_embedded(path)
    }

    /// Whether the definition indexes `path` as a number.
    pub fn is_number(&self, path: &str) -> bool {
        let types = self.definition.types(path);
        types.iter().any(|kind| matches!(kind, FieldType::Number(_)))
    }

    /// The fields that hold string terms.
    pub fn fields(&self) -> impl Iterator<Item = &FieldName> {
        self.parts.iter().flat_map(|part| part.segment.fields.keys()).collect::<BTreeSet<_>>().into_iter()
    }

    /// The terms of `field` from `from` on, in order, each with the number of documents it is in.
    pub fn terms<'a>(&'a self, field: &FieldName, from: &str) -> impl Iterator<Item = (&'a str, usize)> + use<'a> {
        let fields = self.parts.iter().filter_map(|part| part.segment.fields.get(field));
        let mut cursors: Vec<_> = fields.map(|field| (field, field.seek(from))).collect();
        std::iter::from_fn(move || {
            let term = cursors.iter().filter_map(|(field, next)| field.name(*next)).min()?;
            let mut doc_freq = 0;
            for (field, next) in cursors.iter_mut().filter(|(field, next)| field.name(*next) == Some(term)) {
                doc_freq += field.term(*next).map_or(0, field::Term::doc_freq);
                *next += 1;
            }
            Some((term, doc_freq))
        })
    }

    /// The synonym mappings the definition declares.
    pub fn synonym_sources(&self) -> &[SynonymSource] {
        &self.definition.synonyms
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    fn engine() -> Engine {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        engine.upsert(&doc! {"_id": 1, "title": "The Godfather"});
        engine.upsert(&doc! {"_id": 2, "title": "Heat"});
        engine
    }

    fn ids(engine: &Engine, term: &str) -> Vec<Bson> {
        Query::term(&title(), term).run(engine).iter().filter_map(|(doc, _)| engine.id_of(*doc)).collect()
    }

    fn title() -> FieldName {
        FieldName::path("title")
    }

    /// The vectors of a search index come with a schema that also reads `storedSource`, and the
    /// index still keeps what Lucene stores: the `_id`, stored strings (`IndexableFieldFactory`) and
    /// the stored source, which is the whole document for `true` (`StoredSourceDefinition`).
    #[rstest::rstest]
    #[case::included(doc! {"include": ["title"]}, doc! {"_id": 1, "title": "Heat", "plot": "A heist"})]
    #[case::all(Bson::Boolean(true), doc! {"_id": 1, "title": "Heat", "plot": "A heist", "year": 1995})]
    fn a_search_index_that_stores_source_keeps_what_lucene_stores(#[case] stored: impl Into<Bson>, #[case] kept: Document) {
        let definition = doc! {"storedSource": stored.into(), "mappings": {"dynamic": true}};
        let parsed = crate::definition::parse_stored(crate::definition::IndexKind::Search, &definition).unwrap();
        let mut engine = Engine::new("default", &definition).with_vectors(vector::Schema::from(&parsed));
        engine.upsert(&doc! {"_id": 1, "title": "Heat", "plot": "A heist", "year": 1995});
        assert_eq!(engine.element(0), Some(kept));
    }

    #[test]
    fn finds_documents_by_term() {
        assert_eq!(ids(&engine(), "godfather"), vec![Bson::Int32(1)]);
    }

    #[test]
    fn a_replaced_document_is_found_by_its_new_text_only() {
        let mut engine = engine();
        engine.upsert(&doc! {"_id": 1, "title": "Ronin"});
        assert!(ids(&engine, "godfather").is_empty());
        assert_eq!(ids(&engine, "ronin"), vec![Bson::Int32(1)]);
    }

    #[test]
    fn a_deleted_document_is_not_found() {
        let mut engine = engine();
        engine.delete(&Bson::Int32(2));
        assert!(ids(&engine, "heat").is_empty());
    }

    #[test]
    fn roots_count_with_or_without_the_deleted_ones() {
        let fields = doc! {"items": {"type": "embeddedDocuments", "fields": {"n": {"type": "number"}}}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        // One segment, which keeps its deleted document until it is merged, as in Lucene.
        let documents = [1, 2].map(|id| doc! {"_id": id, "items": [{"n": 1}, {"n": 2}]});
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        engine.delete(&Bson::Int32(2));
        assert_eq!((engine.roots(false), engine.roots(true)), (2, 1));
    }

    #[test]
    fn the_terms_of_a_field_are_listed_in_order_with_their_document_counts() {
        let engine = engine();
        let terms: Vec<_> = engine.terms(&title(), "h").collect();
        assert_eq!(terms, [("heat", 1), ("the", 1)]);
    }

    #[test]
    fn changes_apply_in_order_and_merges_keep_the_result() {
        let engine = RwLock::new(Engine::new("default", &doc! {"mappings": {"dynamic": true}}));
        for round in 0..10 {
            for title in ["heat", "ronin"] {
                let read = engine.read().unwrap().read(&[&doc! {"_id": round, "title": title}], |_| ());
                add(&engine, read.into_iter().map(|(analyzed, _)| analyzed).collect());
                if title == "heat" {
                    delete(&engine, &[&Bson::Int32(round)]);
                }
            }
        }
        compact(&engine);
        let engine = engine.into_inner().unwrap();
        assert!(engine.parts.len() < 8);
        assert_eq!((ids(&engine, "heat").len(), ids(&engine, "ronin").len(), engine.num_docs()), (0, 10, 10));
    }

    fn found(engine: &Engine, term: &str) -> Vec<(Bson, u32)> {
        let hits = Query::term(&title(), term).run(engine);
        hits.iter().map(|(doc, score)| (engine.id_of(*doc).unwrap().clone(), score.to_bits())).collect()
    }

    #[test]
    fn a_segment_whose_documents_are_all_replaced_leaves_the_statistics() {
        let documents = |title: &str| (0..4).map(|id| doc! {"_id": id, "title": format!("{title} {id}")}).collect::<Vec<_>>();
        let (mut updated, mut fresh) = (engine(), Engine::new("default", &doc! {"mappings": {"dynamic": true}}));
        updated.merge(vec![updated.analyze(&documents("heat"))]);
        updated.merge(vec![updated.analyze(&documents("heat again"))]);
        fresh.merge(vec![fresh.analyze(&documents("heat again"))]);
        assert_eq!(found(&updated, "heat"), found(&fresh, "heat"));
        (0..4).for_each(|id| updated.delete(&Bson::Int32(id)));
        assert!(updated.parts.is_empty());
    }

    /// Every `_id` of a large segment is found again, whatever its type: the quick check for an
    /// `_id` that a segment does not hold never misses one it does hold.
    #[test]
    fn every_document_of_a_large_segment_is_replaced() {
        let ids = |n: i32| [Bson::Int32(n), Bson::String(format!("id{n}")), Bson::Double(f64::from(n) + 0.5)];
        let documents: Vec<Document> = (0..3000).flat_map(ids).map(|id| doc! {"_id": id, "title": "heat"}).collect();
        let mut engine = engine();
        engine.merge(vec![engine.analyze(&documents)]);
        engine.merge(vec![engine.analyze(&documents)]);
        assert_eq!(engine.num_docs(), 9000);
    }

    /// The sources that disappear during a merge can be any of them, or all.
    #[rstest::rstest]
    fn a_merge_takes_its_place_when_sources_disappeared_meanwhile(
        #[values(&[0], &[4], &[8], &[2, 3, 8], &[0, 1, 2, 3, 4, 5, 6, 7, 8])] gone: &[i32],
    ) {
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let add = |engine: &mut Engine, segment: i32| {
            let documents = [0, 1].map(|n| doc! {"_id": segment * 2 + n, "title": "heat"});
            engine.merge(vec![engine.analyze(&documents)]);
        };
        (0..9).for_each(|segment| add(&mut engine, segment));
        let merge = engine.next_merge().unwrap();
        gone.iter().flat_map(|segment| [segment * 2, segment * 2 + 1]).for_each(|id| engine.delete(&Bson::Int32(id)));
        engine.delete(&Bson::Int32(11));
        add(&mut engine, 9);
        add(&mut engine, 2);
        engine.install(merge.run());
        let mut expected: Vec<i32> = (0..18).filter(|id| !gone.contains(&(id / 2)) && id / 2 != 2 && *id != 11).collect();
        expected.extend([18, 19, 4, 5]);
        assert_eq!(ids(&engine, "heat"), expected.into_iter().map(Bson::Int32).collect::<Vec<_>>());
        assert_eq!(engine.parts.len(), if gone.len() == 9 { 2 } else { 3 });
        let bases: Vec<DocId> = engine.parts.iter().map(|part| part.base).collect();
        assert!(bases.is_sorted() && bases.first() == Some(&0));
    }

    /// As in `EmbeddedDocumentBuilder.valueHandler`, which starts with a single value whatever
    /// the embedded document is in. Only a single number gives a function its value.
    #[test]
    fn a_number_in_an_element_of_an_embedded_array_is_a_single_value() {
        let number = doc! {"type": "number"};
        let fields = |kind: &str| doc! {"mappings": {"fields": {"a": {"type": kind, "fields": {"n": &number}}}}};
        for (kind, value) in [("embeddedDocuments", 7.0), ("document", 2.0)] {
            let mut engine = Engine::new("default", &fields(kind));
            engine.upsert(&doc! {"_id": 1, "a": [{"n": 7}]});
            let boosted = Query::Function(Box::new(Query::Exists("a.n".into())), Expression::boost("a.n".into(), 2.0));
            let query = if kind == "document" { boosted } else { Query::Embedded("a".into(), Box::new(boosted), Aggregate::Sum) };
            assert_eq!(query.run(&engine), [(0, value)], "{kind}");
        }
    }
}
