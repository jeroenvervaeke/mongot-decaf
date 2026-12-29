//! A part of the index: some documents, analyzed once and never changed after that. Documents
//! are analyzed without the index being locked, on as many threads as there are, and a query
//! keeps the segments it reads, whatever happens to the index meanwhile.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bson::{Bson, Document, RawDocumentBuf};
use rustc_hash::{FxHashMap, FxHasher};
use serde::{Deserialize, Serialize};

use super::field::Field;
use super::ids::Ids;
use super::kept::Keeper;
use super::mappings::Definition;
use super::positions::write;
use super::sources::Sources;
use super::typed::{self, Arity};
use super::vector::Serial;
use super::window::{at, bit_set, contains, count, insert, narrow};
use super::{DocId, FieldName, IndexOptions, bm25};
use crate::analysis::Token;
use crate::definition::Norms;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Segment {
    /// The `_id` of every document; an embedded document has none.
    pub ids: Ids,
    /// The documents ordered by the hash of their `_id`.
    by_id: Vec<(u32, DocId)>,
    /// The documents that are not embedded in another one, as a bit set.
    pub roots: Vec<u64>,
    #[serde(serialize_with = "super::saved::sorted")]
    pub embedded: HashMap<DocId, Embedded>,
    #[serde(serialize_with = "super::saved::sorted")]
    pub fields: HashMap<FieldName, Field>,
    pub typed: typed::Columns,
    /// What a search index keeps of each document ([`Keeper`]). For a vector index, what
    /// `returnStoredSource` returns of each, if it stores source.
    #[serde(skip)]
    pub sources: Sources,
    /// The number of every document version in the life of the index.
    /// Ascending, unless the documents are in the order of an index sort.
    pub serials: Vec<Serial>,
    /// The documents by serial number, when those do not ascend.
    by_serial: Vec<DocId>,
}

/// An element of an array that is indexed as a document of its own (`embeddedDocuments`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Embedded {
    /// The path of the array.
    pub path: Arc<str>,
    /// The document the array is in: the root document or another embedded document.
    pub parent: DocId,
}

impl Segment {
    /// Indexes documents, in order. One without `_id` is left out.
    pub fn new<'a>(definition: &Definition, documents: impl IntoIterator<Item = &'a Document>) -> Self {
        let mut draft = Draft { definition, segment: Self::default(), texts: FxHashMap::default(), typed: typed::Draft::default() };
        let mut keeper = Keeper::new(definition);
        for document in documents {
            if let Some(id) = document.get("_id") {
                let source = definition.is_search().then(|| bson::serialize_to_vec(&keeper.kept(document)).unwrap_or_default());
                let doc = draft.add_document(Some(id), &source.unwrap_or_default());
                document.iter().for_each(|(key, value)| draft.gather(doc, key, value, Arity::Single));
            }
        }
        draft.finish()
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// The documents that were added with an `_id`.
    pub fn with_id(&self, id: &Id) -> impl Iterator<Item = DocId> {
        let from = self.by_id.partition_point(|(hash, _)| *hash < id.hash);
        let same_hash = self.by_id.get(from..).unwrap_or_default().iter().take_while(|(hash, _)| *hash == id.hash);
        let is_same = |doc: &DocId| self.ids.key(at(*doc)) == Some(id.bytes.as_slice());
        same_hash.map(|(_, doc)| *doc).filter(is_same)
    }

    /// The document with a serial number.
    pub fn with_serial(&self, serial: Serial) -> Option<DocId> {
        if self.by_serial.is_empty() {
            return self.serials.binary_search(&serial).ok().map(narrow);
        }
        let place = self.by_serial.binary_search_by_key(&Some(&serial), |doc| self.serials.get(at(*doc))).ok()?;
        self.by_serial.get(place).copied()
    }

    /// The highest serial number.
    pub fn last_serial(&self) -> Option<Serial> {
        let last = self.by_serial.last().map_or_else(|| self.serials.last(), |doc| self.serials.get(at(*doc)));
        last.copied()
    }

    /// The serial numbers in ascending order, and the set `docs` with a bit per one of them.
    pub fn in_serial_order<'a>(&'a self, docs: &'a [u64]) -> (Cow<'a, [Serial]>, Cow<'a, [u64]>) {
        if self.by_serial.is_empty() {
            return (Cow::Borrowed(&self.serials), Cow::Borrowed(docs));
        }
        let mut ordered = bit_set(self.len());
        let chosen = self.by_serial.iter().enumerate().filter(|(_, doc)| contains(docs, at(**doc)));
        chosen.for_each(|(place, _)| insert(&mut ordered, place));
        (self.by_serial.iter().filter_map(|doc| self.serials.get(at(*doc)).copied()).collect(), Cow::Owned(ordered))
    }

    /// The document `doc` is in, when `doc` is an embedded document at `path`.
    pub fn parent(&self, doc: DocId, path: &str) -> Option<DocId> {
        self.embedded.get(&doc).filter(|embedded| *embedded.path == *path).map(|embedded| embedded.parent)
    }

    /// The documents that `doc` is embedded in, nearest first; the last one is the root document.
    pub fn ancestors(&self, doc: DocId) -> impl Iterator<Item = DocId> {
        std::iter::successors(self.embedded.get(&doc), |embedded| self.embedded.get(&embedded.parent)).map(|e| e.parent)
    }

    /// The documents embedded in `doc`, at any depth, each after its parent.
    pub fn descendants(&self, doc: DocId) -> impl Iterator<Item = DocId> {
        let inside = move |child: &DocId| self.ancestors(*child).any(|ancestor| ancestor == doc);
        (doc + 1..).take_while(|child| self.embedded.contains_key(child)).filter(inside)
    }

    /// Orders the documents by `_id`, once all are there.
    pub fn index_ids(&mut self) {
        let own = (0..).zip(self.ids.keys()).filter_map(|(doc, key)| Some((id_hash(key?), doc)));
        self.by_id = own.collect();
        self.by_id.sort_unstable();
        self.roots = bit_set(self.ids.len());
        self.by_id.iter().for_each(|(_, doc)| insert(&mut self.roots, at(*doc)));
    }

    /// Orders the documents by serial number, if they are not in that order.
    pub fn index_serials(&mut self) {
        if !self.serials.is_sorted() {
            self.by_serial = (0..narrow(self.len())).collect();
            self.by_serial.sort_by_key(|doc| self.serials.get(at(*doc)));
        }
    }
}

/// An `_id` value. Two are equal when their BSON bytes are.
pub struct Id {
    hash: u32,
    bytes: Vec<u8>,
}

impl Id {
    pub fn new(id: &Bson) -> Self {
        Self::of_key(id_key(id))
    }

    /// The `_id` with the bytes that [`id_key`] gives.
    pub fn of_key(bytes: Vec<u8>) -> Self {
        Self { hash: id_hash(&bytes), bytes }
    }
}

/// The hash of the bytes of an `_id`, by which documents are ordered in `by_id`.
fn id_hash(bytes: &[u8]) -> u32 {
    let mut hasher = FxHasher::default();
    bytes.hash(&mut hasher);
    u32::try_from(hasher.finish() >> 32).unwrap_or_default()
}

/// The bits of [`Part::may_hold`] for the `_id`s of `segment`, a power of two of them.
fn id_bits(segment: &Segment) -> Vec<u64> {
    let mut bits = bit_set((segment.by_id.len() * 8).next_power_of_two().max(64));
    let words = bits.len();
    segment.by_id.iter().for_each(|(hash, _)| insert(&mut bits, id_bit(*hash, words)));
    bits
}

/// The bit of an `_id` hash in a set of `words` words, a power of two.
fn id_bit(hash: u32, words: usize) -> usize {
    usize::try_from(hash).unwrap_or_default() & (words * 64 - 1)
}

/// An `_id` value as bytes that compare.
pub fn id_key(id: &Bson) -> Vec<u8> {
    let mut wrapper = Document::new();
    wrapper.insert("", id.clone());
    RawDocumentBuf::try_from(&wrapper).map(RawDocumentBuf::into_bytes).unwrap_or_default()
}

/// A segment that is being filled.
struct Draft<'a> {
    definition: &'a Definition,
    segment: Segment,
    texts: FxHashMap<FieldName, Text>,
    typed: typed::Draft,
}

/// A string field of the documents so far.
#[derive(Default)]
struct Text {
    terms: FxHashMap<String, Postings>,
    norms: Vec<u8>,
    /// What the field has in the last document: the position of its last token, its length and
    /// the number of distinct terms. The values of a field are indexed as one text.
    doc: Option<DocId>,
    position: u32,
    length: u32,
    distinct: u32,
}

/// The documents of a term with its frequency in each, and its encoded positions.
#[derive(Default)]
struct Postings {
    docs: Vec<(DocId, u32)>,
    positions: Vec<u8>,
    last: u32,
}

impl Draft<'_> {
    fn add_document(&mut self, id: Option<&Bson>, source: &[u8]) -> DocId {
        self.segment.sources.push(source);
        self.segment.ids.push(id);
        narrow(self.segment.ids.len() - 1)
    }

    /// Indexes the field at `path` of the document `doc`: the strings at and below it, and the
    /// typed values. An element of an embedded documents array becomes a document of its own.
    fn gather(&mut self, doc: DocId, path: &str, value: &Bson, arity: Arity) {
        self.typed.add_present(self.definition, doc, path, arity);
        self.gather_value(doc, path, value, arity);
    }

    fn gather_value(&mut self, doc: DocId, path: &str, value: &Bson, arity: Arity) {
        self.typed.add_value(self.definition, doc, path, value, arity);
        match value {
            Bson::Array(items) => items.iter().for_each(|item| self.gather_value(doc, path, item, Arity::Multiple)),
            Bson::Document(fields) => {
                let mut owner = (doc, arity);
                if self.definition.is_embedded(path) {
                    // As in `EmbeddedDocumentBuilder`, whose fields start as single values again.
                    owner = (self.add_document(None, &[]), Arity::Single);
                    self.segment.embedded.insert(owner.0, Embedded { path: path.into(), parent: doc });
                }
                for (key, value) in fields {
                    self.gather(owner.0, &format!("{path}.{key}"), value, owner.1);
                }
            }
            Bson::String(text) => {
                if let Some(autocomplete) = self.definition.autocomplete(path) {
                    self.text(FieldName::autocomplete(path)).add(
                        doc,
                        IndexOptions::default(),
                        Norms::Include,
                        autocomplete.analyze_value(text),
                    );
                }
                let Some(base) = self.definition.string(path) else {
                    return;
                };
                let multis = base.multi.iter().map(|(name, multi)| (Some(name), multi));
                for (multi, mapping) in std::iter::once((None, base)).chain(multis) {
                    let value = self.definition.analyzer(mapping).analyze_value(text);
                    let field = FieldName { path: path.into(), multi: multi.cloned() };
                    self.text(field).add(doc, mapping.index_options, mapping.norms, value);
                }
            }
            _ => {}
        }
    }

    fn text(&mut self, field: FieldName) -> &mut Text {
        self.texts.entry(field).or_default()
    }

    fn finish(self) -> Segment {
        let mut segment = self.segment;
        let docs = segment.len();
        segment.index_ids();
        segment.sources.finish();
        segment.fields = self.texts.into_iter().map(|(name, text)| (name, text.finish(docs))).collect();
        segment.typed = self.typed.columns(docs);
        segment
    }
}

impl Text {
    /// Adds the tokens of one value, as Lucene's indexing chain does, and the positions after them.
    fn add(&mut self, doc: DocId, options: IndexOptions, norms: Norms, (tokens, end_gap): (Vec<Token>, u32)) {
        if self.doc != Some(doc) {
            (self.doc, self.position, self.length, self.distinct) = (Some(doc), 0, 0, 0);
        }
        for token in tokens {
            self.position += token.position_increment;
            self.length += u32::from(token.position_increment > 0);
            let postings = self.terms.entry(token.term).or_default();
            match postings.docs.last_mut() {
                // A field that keeps no frequencies has each term once.
                Some((last, _)) if *last == doc && options == IndexOptions::Docs => continue,
                Some((last, freq)) if *last == doc => *freq += 1,
                _ => {
                    postings.docs.push((doc, 1));
                    postings.last = 0;
                    self.distinct += 1;
                }
            }
            write(&mut postings.positions, self.position - postings.last);
            postings.last = self.position;
        }
        self.position += end_gap;
        if self.distinct > 0 {
            // Without frequencies, a field is as long as its number of distinct terms.
            let length = match norms {
                // Lucene reads the norm of a field without norms as 1.
                Norms::Omit => 1,
                Norms::Include if options == IndexOptions::Docs => self.distinct,
                Norms::Include => self.length,
            };
            self.norms.resize(at(doc) + 1, 0);
            self.norms.last_mut().into_iter().for_each(|norm| *norm = bm25::encode_length(length));
        }
    }

    fn finish(mut self, docs: usize) -> Field {
        self.norms.resize(docs, 0);
        let mut field = Field::new(self.norms);
        let mut terms: Vec<(String, Postings)> = self.terms.into_iter().collect();
        terms.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        terms.iter().for_each(|(term, postings)| field.push(term, &postings.docs, &postings.positions));
        field.shrink();
        field
    }
}

/// A segment with its place in the index, and the documents deleted from it since.
#[derive(Debug, Clone)]
pub struct Part {
    /// Tells the segment from every other one this process made, to save it only once.
    pub key: u64,
    /// The number of its first document in the index.
    pub base: DocId,
    pub segment: Arc<Segment>,
    /// The deleted root documents, as a bit set.
    pub deleted: Arc<Vec<u64>>,
    pub deletions: usize,
    /// A bit for the hash of each `_id`, eight bits per document: most `_id`s the segment does
    /// not hold need no search.
    ids: Arc<Vec<u64>>,
}

impl Part {
    pub fn new(segment: Segment) -> Self {
        static KEYS: AtomicU64 = AtomicU64::new(0);
        let key = KEYS.fetch_add(1, Ordering::Relaxed);
        let ids = Arc::new(id_bits(&segment));
        Self { key, base: 0, deleted: Arc::new(bit_set(segment.len())), deletions: 0, segment: Arc::new(segment), ids }
    }

    /// False when the segment holds no document with this `_id`.
    fn may_hold(&self, id: &Id) -> bool {
        contains(&self.ids, id_bit(id.hash, self.ids.len()))
    }

    /// Whether every document is deleted.
    pub fn is_deleted(&self) -> bool {
        self.deletions > 0 && self.deletions == count(&self.segment.roots)
    }

    pub fn delete(&mut self, doc: DocId) {
        if !contains(&self.deleted, at(doc)) {
            let deleted: &mut Vec<u64> = Arc::make_mut(&mut self.deleted);
            insert(deleted, at(doc));
            self.deletions += 1;
        }
    }

    /// Deletes the documents with an `_id`. Gives the serial numbers of those.
    pub fn delete_id(&mut self, id: &Id) -> Vec<Serial> {
        if !self.may_hold(id) {
            return Vec::new();
        }
        let segment = self.segment.clone();
        let live: Vec<DocId> = segment.with_id(id).filter(|doc| !contains(&self.deleted, at(*doc))).collect();
        live.iter().for_each(|doc| self.delete(*doc));
        live.iter().filter_map(|doc| segment.serials.get(at(*doc)).copied()).collect()
    }

    /// Whether `doc`, a root or embedded document, belongs to a document that is not deleted.
    pub fn is_live(&self, doc: DocId) -> bool {
        !contains(&self.deleted, at(self.segment.ancestors(doc).last().unwrap_or(doc)))
    }
}
