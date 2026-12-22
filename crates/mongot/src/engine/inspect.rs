//! What the reply features read from the index besides matches: the numbers behind a score, the
//! fields of a document with their tokens, and what the columns of a path hold.

use std::borrow::Cow;

use bson::{Bson, Document};

use super::node::float;
use super::plan::statistics;
use super::typed::Arity;
use super::{DocId, Engine, FieldName, FieldType, IndexOptions, Similarity, TermPattern, Value, bm25};
use crate::analysis::Token;

/// The statistics of a string field that a score uses, over deleted documents too.
#[derive(Debug, Clone, Copy)]
pub struct Statistics {
    pub doc_count: u64,
    /// `BM25Similarity.avgFieldLength`.
    pub average_length: f32,
    pub similarity: Similarity,
}

impl Engine {
    /// The index definition as it was given.
    pub fn definition(&self) -> &Document {
        &self.definition.document
    }

    /// The path of the embedded documents that `path` is a field of, if it is not a field of the
    /// root document.
    pub fn embedded_root<'a>(&self, path: &'a str) -> Option<&'a str> {
        self.definition.embedded_root(path)
    }

    /// Whether the definition indexes any array as embedded documents.
    pub fn has_embedded(&self) -> bool {
        self.definition.has_embedded()
    }

    pub fn similarity(&self, field: &FieldName) -> Similarity {
        let own = if *field == FieldName::autocomplete(&field.path) {
            self.definition.types(&field.path).iter().find_map(|kind| match kind {
                FieldType::Autocomplete(mapping) => mapping.similarity,
                _ => None,
            })
        } else {
            self.string_mapping(field).and_then(|mapping| mapping.similarity)
        };
        own.unwrap_or_default()
    }

    /// Whether the definition sets a similarity on any field.
    pub fn has_similarity(&self) -> bool {
        self.definition.has_similarity()
    }

    /// Whether the text of a string field is kept; `None` when the field is not one.
    pub fn is_stored(&self, field: &FieldName) -> Option<bool> {
        self.string_mapping(field).map(|mapping| mapping.store != Some(false))
    }

    /// What a string field keeps per term.
    pub fn index_options(&self, field: &FieldName) -> IndexOptions {
        self.string_mapping(field).map(|mapping| mapping.index_options).unwrap_or_default()
    }

    fn string_mapping(&self, field: &FieldName) -> Option<&super::mappings::StringMapping> {
        let base = self.definition.string(&field.path)?;
        field.multi.as_ref().map_or(Some(base), |multi| base.multi.get(multi))
    }

    /// The tokens that the field indexes for one of its values, and how many positions of removed
    /// words follow them.
    pub fn tokens(&self, field: &FieldName, text: &str) -> (Vec<Token>, u32) {
        match self.autocomplete(&field.path) {
            Some(autocomplete) if *field == FieldName::autocomplete(&field.path) => autocomplete.analyze_value(text),
            _ => self.string_mapping(field).map(|mapping| self.definition.analyzer(mapping).analyze_value(text)).unwrap_or_default(),
        }
    }

    #[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::as_conversions, reason = "as in Lucene")]
    pub fn statistics(&self, field: &FieldName) -> Option<Statistics> {
        let (doc_count, tokens) = statistics(&self.postings(field));
        let average_length = (tokens as f64 / doc_count as f64) as f32;
        let similarity = self.similarity(field);
        (doc_count > 0).then(|| Statistics { doc_count: u64::try_from(doc_count).unwrap_or(u64::MAX), average_length, similarity })
    }

    /// The terms that are in any document, with how many.
    pub fn known<'t>(&self, field: &FieldName, terms: impl IntoIterator<Item = &'t str>) -> Vec<(&'t str, usize)> {
        let fields = self.postings(field);
        terms.into_iter().map(|term| (term, self.doc_freq(&fields, term))).filter(|(_, count)| *count > 0).collect()
    }

    /// The terms of a field that a pattern selects.
    pub fn matching<'a>(&'a self, field: &FieldName, pattern: &TermPattern) -> impl Iterator<Item = &'a str> {
        let terms = self.terms(field, &pattern.prefix).map(|(term, _)| term);
        terms.take_while(|term| term.starts_with(&pattern.prefix)).filter(|term| pattern.matches(term))
    }

    /// How often a document has any of the terms, if it has one.
    pub fn term_freq(&self, field: &FieldName, terms: &[String], doc: DocId) -> Option<f32> {
        let (part, own) = self.part(doc)?;
        let field = part.segment.fields.get(field)?;
        terms.iter().filter_map(|term| field.find(term)?.freq_in(own)).map(float).reduce(|a, b| a + b)
    }

    /// The length of the field in a document as its norm keeps it.
    pub fn length(&self, field: &FieldName, doc: DocId) -> f32 {
        let norm = self.part(doc).and_then(|(part, doc)| Some(part.segment.fields.get(field)?.norms.get(doc)));
        bm25::stored_length(norm.filter(|norm| *norm > 0).unwrap_or(1))
    }

    /// The documents embedded in `doc`, at any depth.
    pub fn descendants(&self, doc: DocId) -> impl Iterator<Item = DocId> {
        self.part(doc).into_iter().flat_map(|(part, doc)| part.segment.descendants(doc).map(|child| part.base + child))
    }

    /// The documents that `doc` is embedded in, nearest first, each with its own path.
    pub fn lineage(&self, doc: DocId) -> impl Iterator<Item = (DocId, Option<&str>)> {
        self.part(doc).into_iter().flat_map(|(part, doc)| {
            let path = |doc: DocId| part.segment.embedded.get(&doc).map(|embedded| &*embedded.path);
            part.segment.ancestors(doc).map(move |doc| (part.base + doc, path(doc)))
        })
    }

    /// What every document scores when an index with embedded documents is searched without an
    /// operator: the reference looks for the term that marks root documents, or those at `scope`.
    pub fn marker_score(&self, scope: Option<&str>) -> f32 {
        let embedded = || self.parts.iter().flat_map(|part| part.segment.embedded.values());
        let (docs, marked) = match scope {
            Some(path) => (embedded().count(), embedded().filter(|embedded| *embedded.path == *path).count()),
            None => [self.max_doc() - embedded().count(); 2].into(),
        };
        let tokens = u64::try_from(docs).unwrap_or(u64::MAX);
        bm25::Scorer::new(Similarity::Bm25, (docs, tokens), &[("", marked)], 1.0).score(1.0, bm25::encode_length(1))
    }

    /// The number that Lucene gives a document, where it counts from and its number there.
    /// Lucene puts embedded documents before the one they are in, and we put them after it.
    pub fn lucene_doc(&self, doc: DocId) -> (DocId, DocId) {
        let (inside, around) = (self.descendants(doc).fold(0, |count, _| count + 1), self.lineage(doc).fold(0, |count, _| count + 1));
        self.part(doc).map_or((0, 0), |(part, doc)| (part.base, doc + inside - around))
    }

    /// The root document that `doc` is, or is embedded in.
    pub fn root_of(&self, doc: DocId) -> DocId {
        self.lineage(doc).last().map_or(doc, |(doc, _)| doc)
    }

    /// The source of a document, root or embedded.
    pub fn element(&self, doc: DocId) -> Option<Document> {
        let root = self.root_of(doc);
        let (part, own) = self.part(root)?;
        let source = part.segment.sources.document(own)?;
        // Embedded documents are numbered in the order indexing meets them.
        let mut before = doc - root;
        if before == 0 { Some(source) } else { self.nth_embedded(source, "", &mut before) }
    }

    fn nth_embedded(&self, document: Document, prefix: &str, before: &mut DocId) -> Option<Document> {
        document.into_iter().find_map(|(key, value)| self.nth_embedded_at(value, &format!("{prefix}{key}"), before))
    }

    fn nth_embedded_at(&self, value: Bson, path: &str, before: &mut DocId) -> Option<Document> {
        match value {
            Bson::Array(items) => items.into_iter().find_map(|item| self.nth_embedded_at(item, path, before)),
            Bson::Document(fields) => {
                *before -= DocId::from(self.is_embedded(path));
                if *before == 0 { Some(fields) } else { self.nth_embedded(fields, &format!("{path}."), before) }
            }
            _ => None,
        }
    }

    /// Every value of a column that is alone, or that is in an array, with its document.
    pub fn column(&self, path: &str, multiple: bool) -> impl Iterator<Item = (DocId, Cow<'_, Value>)> {
        let wanted = if multiple { Arity::Multiple } else { Arity::Single };
        self.reader(path).into_all().filter(move |(_, arity, _)| *arity == wanted).map(|(doc, _, value)| (doc, value))
    }

    /// The single number of a document at a path.
    pub fn number(&self, path: &str, doc: DocId) -> Option<f64> {
        let (part, doc) = self.part(doc)?;
        part.segment.typed.numbers(path)?.number(doc)
    }

    /// The types `path` is indexed as on the documents embedded at `scope`, or on root documents.
    pub fn types(&self, path: &str, scope: Option<&str>) -> &[FieldType] {
        if self.definition.embedded_root(path) == scope { self.definition.types(path) } else { &[] }
    }

    /// The number of documents, root, embedded and deleted ones (`IndexReader.maxDoc`).
    pub fn max_doc(&self) -> usize {
        self.parts.iter().map(|part| part.segment.len()).sum()
    }
}
