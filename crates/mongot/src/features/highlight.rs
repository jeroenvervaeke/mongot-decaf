//! `highlight`: the passages of the stored text around the terms a query asks for, as Lucene's
//! `UnifiedHighlighter` finds and scores them (`LuceneUnifiedHighlighter`, `HighlightResolver`).
//! Offsets count UTF-16 units, as they do in Lucene.

mod terms;

use std::collections::BTreeMap;

use bson::{Bson, Document, doc};
use serde::{Deserialize, Serialize};

use crate::analysis::{Units, sentences};
use crate::bsonx::OneOrMore;
use crate::engine::{Engine, FieldName, IndexOptions, Query};
use crate::java;
use crate::query::options::{Bounded, Path};
use terms::{Occurrence, Terms};

/// `UnresolvedHighlight`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Highlight {
    path: OneOrMore<Path>,
    max_num_passages: Option<Bounded<1, { i32::MAX }>>,
    max_chars_to_examine: Option<Bounded<1, { i32::MAX }>>,
}

/// Highlights the hits of one query.
pub struct Highlighter<'a> {
    engine: &'a Engine,
    /// The fields to highlight, in the order of their shown paths.
    fields: Vec<FieldName>,
    terms: Terms,
    max_passages: usize,
    max_length: usize,
}

/// `SearchHighlight`: one passage.
#[derive(Debug, Serialize)]
struct Shown {
    score: f64,
    path: bson::Bson,
    texts: Vec<Text>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Text {
    value: String,
    #[serde(rename = "type")]
    kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Kind {
    Hit,
    Text,
}

/// Lucene's `Passage`: a stretch of text with the occurrences in it.
#[derive(Debug, Clone, PartialEq)]
struct Passage {
    start: usize,
    end: usize,
    matches: Vec<Occurrence>,
    score: f32,
}

/// `UnifiedHighlighter.MULTIVAL_SEP_CHAR`: what stands between the values of a field.
const SEPARATOR: u16 = 0;

impl<'a> Highlighter<'a> {
    /// Resolves the paths to highlight against the index. `operator` is the query document and
    /// `query` what it builds.
    pub fn new(
        highlight: &Highlight,
        engine: &'a Engine,
        operator: &Document,
        query: &Query,
        root: Option<&str>,
        explained: bool,
    ) -> Result<Self, String> {
        let mut autocompleted = Autocompleted::default();
        autocompleted.collect(operator, engine, root);
        let mut fields: Vec<FieldName> = Vec::new();
        let (wildcards, named): (Vec<&Path>, Vec<&Path>) = highlight.path.0.iter().partition(|path| matches!(path, Path::Wildcard(_)));
        for path in wildcards.into_iter().chain(named) {
            for field in Path::resolve(std::slice::from_ref(path), engine, root) {
                let in_scope = engine.embedded_root(&field.path) == root;
                let stored = engine.is_stored(&field).filter(|_| in_scope);
                let resolved = match (autocompleted.only(&field), stored) {
                    (true, _) => FieldName::autocomplete(&field.path),
                    (false, Some(true)) => field,
                    _ if matches!(path, Path::Wildcard(_)) => continue,
                    (false, Some(false)) => {
                        return Err(format!("Highlights can not be generated for path:{field}. Index definition specifies store:false"));
                    }
                    (false, None) => {
                        return Err(format!(
                            "Highlights cannot be generated. Path: \"{field}\" is not stored statically or dynamically indexed."
                        ));
                    }
                };
                if !fields.contains(&resolved) {
                    fields.push(resolved);
                }
            }
        }
        fields.sort_by_key(|field| shown(field).to_string());
        let limit = |limit: &Option<Bounded<1, { i32::MAX }>>, default| {
            limit.as_ref().and_then(|limit| usize::try_from(limit.0).ok()).unwrap_or(default)
        };
        let (max_passages, max_length) = (limit(&highlight.max_num_passages, 5), limit(&highlight.max_chars_to_examine, 500_000));
        Ok(Self { engine, fields, terms: Terms::of(query, !explained), max_passages, max_length })
    }

    /// The highlights of a document, root or embedded, from its source: by path, then by their place in the text.
    pub fn of(&self, source: &Document) -> Vec<Document> {
        let fields = self.fields.iter().flat_map(|field| self.field(field, source));
        fields.filter_map(|shown| bson::serialize_to_document(&shown).ok()).collect()
    }

    fn field(&self, field: &FieldName, source: &Document) -> Vec<Shown> {
        let values = texts(source, self.engine.embedded_root(&field.path), &field.path);
        let mut content: Vec<u16> = Vec::new();
        for (at, value) in values.iter().enumerate() {
            content.extend((at > 0).then_some(SEPARATOR));
            content.extend(value.encode_utf16());
        }
        let whole = content.len();
        content.truncate(self.max_length);
        // Text that is analyzed again is cut first; offsets in the index are of the whole text.
        let occurrences = if self.reads_postings(field) || whole == content.len() {
            self.terms.occurrences(self.engine, field, &values)
        } else {
            let cut = String::from_utf16_lossy(&content);
            self.terms.occurrences(self.engine, field, &cut.split('\0').collect::<Vec<_>>())
        };
        let FieldName { path, multi } = shown(field);
        let path: bson::Bson = match multi {
            Some(multi) => doc! {"value": &*path, "multi": multi}.into(),
            None => (*path).into(),
        };
        let shown = |passage: Passage| Shown { score: passage.score.into(), path: path.clone(), texts: formatted(&passage, &content) };
        passages(&content, occurrences, self.max_passages).into_iter().map(shown).collect()
    }

    /// A field that no segment has, like the string field of a path with values of other types
    /// only, has no offsets to read.
    fn reads_postings(&self, field: &FieldName) -> bool {
        let indexed = self.engine.statistics(field).is_some();
        indexed && self.engine.index_options(field) == IndexOptions::Offsets && !self.terms.needs_analysis()
    }

    /// `HighlightStats` without its timings.
    pub fn explain(&self) -> Document {
        let source = |field| match () {
            () if self.terms.is_empty() => "noneNeeded",
            () if self.reads_postings(field) => "postings",
            () => "analysis",
        };
        // The reference keeps the paths in a `HashMap`. Paths in one bucket come in the reverse
        // of the order a wildcard resolves them in (seen on three indexes; the cause is unknown).
        let resolved = self.engine.term_paths();
        let mut fields: Vec<&FieldName> = self.fields.iter().collect();
        let position = |field: &FieldName| resolved.iter().position(|path| *path == &*field.path).map(std::cmp::Reverse);
        fields.sort_by_key(|field| (position(field), self.engine.lucene_field(field)));
        let mut paths: Vec<(String, &str)> = fields.into_iter().map(|field| (self.engine.lucene_field(field), source(field))).collect();
        let size = paths.len();
        paths.sort_by_key(|(name, _)| java::hash_slot(name, size));
        let names: Vec<&String> = paths.iter().map(|(name, _)| name).collect();
        let sources: Document = paths.iter().map(|(name, source)| (name.clone(), Bson::from(*source))).collect();
        doc! {"resolvedHighlightPaths": names, "offsetSources": sources}
    }
}

/// The path as a highlight names it (`StringPath`).
fn shown(field: &FieldName) -> FieldName {
    let multi = field.multi.clone().filter(|_| *field != FieldName::autocomplete(&field.path));
    FieldName { path: field.path.clone(), multi }
}

/// The paths that a query searches with `autocomplete`, and the fields it searches as strings.
/// A path of the first kind only is highlighted by its grams.
#[derive(Default)]
struct Autocompleted {
    grams: Vec<String>,
    strings: Vec<FieldName>,
}

impl Autocompleted {
    fn collect(&mut self, operator: &Document, engine: &Engine, root: Option<&str>) {
        for (name, options) in operator {
            let Some(options) = options.as_document() else {
                continue;
            };
            match name.as_str() {
                "autocomplete" => self.grams.extend(options.get_str("path").map(str::to_owned)),
                "compound" => {
                    let clauses = ["filter", "must", "mustNot", "should"].into_iter().filter_map(|clause| options.get(clause));
                    let clauses = clauses.flat_map(|clause| clause.as_array().map_or(std::slice::from_ref(clause), Vec::as_slice));
                    clauses.filter_map(|clause| clause.as_document()).for_each(|clause| self.collect(clause, engine, root));
                }
                "phrase" | "regex" | "search" | "term" | "text" | "wildcard" => {
                    if let Ok(WithPath { path }) = bson::deserialize_from_document(options.clone()) {
                        self.strings.extend(Path::resolve(&path.0, engine, root));
                    }
                }
                _ => {}
            }
        }
    }

    fn only(&self, field: &FieldName) -> bool {
        field.multi.is_none() && self.grams.iter().any(|path| **path == *field.path) && !self.strings.contains(field)
    }
}

#[derive(Deserialize)]
struct WithPath {
    path: OneOrMore<Path>,
}

/// The strings of a document at `path`, which is a field of the documents embedded at `root`.
fn texts<'d>(document: &'d Document, root: Option<&str>, path: &str) -> Vec<&'d str> {
    let below = root.and_then(|root| path.strip_prefix(root)?.strip_prefix('.')).unwrap_or(path);
    let values = super::stored_source::values(document, below);
    values.into_iter().filter_map(|value| value.as_str()).collect()
}

/// `FieldHighlighter.highlightOffsetsEnums`: the sentences around the occurrences, the best
/// `limit` of them, in the order of the text.
fn passages(content: &[u16], occurrences: Vec<Occurrence>, limit: usize) -> Vec<Passage> {
    let sentences = Sentences::of(content);
    let mut kept: Vec<Passage> = Vec::new();
    let mut add = |mut passage: Passage| {
        passage.score = score(&passage, content.len());
        let worst = kept.iter().enumerate().min_by(|(_, a), (_, b)| a.score.total_cmp(&b.score).then(a.start.cmp(&b.start)));
        match worst.map(|(at, worst)| (at, worst.score)).filter(|_| kept.len() == limit) {
            Some((_, score)) if passage.score < score => {}
            Some((at, score)) => {
                // The new passage replaces the worst one, unless it ties and starts earlier.
                let earlier = passage.score == score && kept.get(at).is_some_and(|worst| passage.start < worst.start);
                if !earlier {
                    kept.remove(at);
                    kept.push(passage);
                }
            }
            None => kept.push(passage),
        }
    };
    let (mut current, mut last_end) = (None::<Passage>, 0);
    for occurrence in occurrences {
        let (start, end) = (occurrence.start, occurrence.end);
        if start < content.len() && end > content.len() {
            continue;
        }
        if current.as_ref().is_none_or(|passage| start >= passage.end) {
            current.take().into_iter().for_each(&mut add);
            if start >= content.len() {
                break;
            }
            let center = start + (end - start) / 2;
            let from = start.min(sentences.before((start + 1).max(center)).max(last_end));
            last_end = end.max(sentences.after(center.min(end.saturating_sub(1))).min(content.len()));
            current = Some(Passage { start: from, end: last_end, matches: Vec::new(), score: 0.0 });
        }
        if let Some(passage) = &mut current {
            passage.matches.push(occurrence);
        }
    }
    current.into_iter().for_each(add);
    kept.sort_by_key(|passage| passage.start);
    kept
}

/// The sentence boundaries of every value of a field (`SplittingBreakIterator`).
struct Sentences(Vec<Vec<usize>>);

impl Sentences {
    fn of(content: &[u16]) -> Self {
        let values = content.split(|unit| *unit == SEPARATOR).scan(0, |start, value| {
            let text = String::from_utf16_lossy(value);
            let units = Units::of(&text);
            let boundaries = sentences::breaks(&text).into_iter().map(|at| *start + units.at(at)).collect();
            *start += value.len() + 1;
            Some(boundaries)
        });
        Self(values.collect())
    }

    /// The last boundary before `offset`, in the value of the character before it.
    fn before(&self, offset: usize) -> usize {
        self.value(offset.saturating_sub(1)).iter().rev().find(|at| **at < offset).copied().unwrap_or(0)
    }

    /// The first boundary after `offset`.
    fn after(&self, offset: usize) -> usize {
        self.value(offset).iter().find(|at| **at > offset).copied().unwrap_or(usize::MAX)
    }

    fn value(&self, offset: usize) -> &[usize] {
        let following = self.0.partition_point(|value| value.first().is_some_and(|start| *start <= offset));
        following.checked_sub(1).and_then(|at| self.0.get(at)).map_or(&[], Vec::as_slice)
    }
}

/// `PassageScorer`, in its float arithmetic.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::as_conversions,
    reason = "Lucene computes these as floats, with logarithms in double"
)]
fn score(passage: &Passage, content_length: usize) -> f32 {
    const K1: f32 = 1.2;
    const B: f32 = 0.75;
    /// A typical length of an English sentence.
    const PIVOT: f32 = 87.0;
    let mut freqs: Vec<(&str, usize, u32)> = Vec::new();
    for occurrence in &passage.matches {
        match freqs.iter_mut().find(|(term, ..)| *term == occurrence.term) {
            Some((.., in_passage)) => *in_passage += 1,
            None => freqs.push((&occurrence.term, occurrence.freq, 1)),
        }
    }
    let documents = 1.0 + content_length as f32 / PIVOT;
    let norm = K1 * ((1.0 - B) + B * ((passage.end - passage.start) as f32 / PIVOT));
    let sum = freqs.iter().fold(0.0, |sum, (_, in_document, in_passage)| {
        let weight = (K1 + 1.0) * (1.0 + (f64::from(documents) + 0.5) / (*in_document as f64 + 0.5)).ln() as f32;
        let freq = *in_passage as f32;
        sum + f64::from(freq / (freq + norm) * weight)
    });
    (sum * f64::from(1.0 + 1.0 / f64::from(PIVOT + passage.start as f32).ln() as f32)) as f32
}

/// `LuceneSearchHighlightsFormatter.getHighlights`: the passage as hits, where occurrences that
/// touch are one, and the texts around them.
fn formatted(passage: &Passage, content: &[u16]) -> Vec<Text> {
    let mut hits: BTreeMap<usize, usize> = BTreeMap::new();
    let mut ranges: Vec<(usize, usize)> = passage.matches.iter().map(|occurrence| (occurrence.start, occurrence.end)).collect();
    ranges.sort_unstable();
    for (start, end) in ranges {
        match hits.last_entry() {
            Some(mut last) if *last.get() >= start => *last.get_mut() = end.max(*last.get()),
            _ => drop(hits.insert(start, end)),
        }
    }
    let mut texts = Vec::new();
    let mut add = |range: std::ops::Range<usize>, kind| {
        if let Some(units) = content.get(range).filter(|units| !units.is_empty()) {
            texts.push(Text { value: String::from_utf16_lossy(units), kind });
        }
    };
    let mut at = passage.start;
    for (start, end) in hits {
        add(at..start, Kind::Text);
        add(start..end, Kind::Hit);
        at = end;
    }
    add(at..passage.end, Kind::Text);
    texts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, terms: &[&str], limit: usize) -> Vec<Vec<String>> {
        let content: Vec<u16> = text.encode_utf16().collect();
        let mut occurrences: Vec<Occurrence> = Vec::new();
        for term in terms {
            let starts: Vec<usize> = text.match_indices(term).map(|(at, _)| text[..at].encode_utf16().count()).collect();
            let freq = starts.len();
            occurrences.extend(starts.into_iter().map(|start| Occurrence {
                start,
                end: start + term.encode_utf16().count(),
                term: (*term).into(),
                freq,
            }));
        }
        occurrences.sort_by_key(|occurrence| occurrence.start);
        let show = |text: Text| if text.kind == Kind::Hit { format!("<{}>", text.value) } else { text.value };
        let passages = passages(&content, occurrences, limit);
        passages.iter().map(|passage| formatted(passage, &content).into_iter().map(show).collect()).collect()
    }

    #[rstest::rstest]
    #[case::a_passage_is_a_sentence("One cat. Two dogs. A cat!", &["cat"], 5, &[&["One ", "<cat>", ". "][..], &["A ", "<cat>", "!"]])]
    #[case::the_best_passages_are_kept_in_text_order("A dog. A cat dog. A dog.", &["cat", "dog"], 1, &[&["A ", "<cat>", " ", "<dog>", ". "][..]])]
    #[case::values_are_passages_of_their_own("a cat\0the cat", &["cat"], 5, &[&["a ", "<cat>"][..], &["the ", "<cat>"]])]
    #[case::offsets_are_utf_16("\u{1f600} cat", &["cat"], 5, &[&["\u{1f600} ", "<cat>"][..]])]
    #[case::sentences_end_at_utf_16_offsets("\u{1f600}\u{1f600}. A dog. The cat. Dogs", &["cat"], 5, &[&["The ", "<cat>", ". "][..]])]
    #[case::touching_hits_are_one("catdog", &["cat", "dog"], 5, &[&["<catdog>"][..]])]
    fn passages_are_the_sentences_with_hits(
        #[case] text: &str,
        #[case] terms: &[&str],
        #[case] limit: usize,
        #[case] expected: &[&[&str]],
    ) {
        assert_eq!(found(text, terms, limit), expected);
    }

    #[test]
    fn a_passage_scores_by_its_hits_length_and_place() {
        // Recorded from the Java mongot for "red apple pie".
        let matches = vec![Occurrence { start: 4, end: 9, term: "apple".into(), freq: 1 }];
        assert_eq!(score(&Passage { start: 0, end: 13, matches, score: 0.0 }, 13), 1.392_324);
    }

    // Checked against the reference: a wildcard also resolves the string field of a path whose
    // values are all of other types, and Lucene analyzes a field it does not have.
    #[test]
    fn a_string_field_that_no_segment_has_is_analyzed() {
        let definition = bson::doc! {"mappings": {"dynamic": true}};
        let mut engine = Engine::new("default", &definition);
        let read = engine.read(&[&bson::doc! {"_id": 1, "s": "cat", "b": true}], |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        let operator = bson::doc! {"text": {"path": "s", "query": "cat"}};
        let query = crate::query::parse_operator(&crate::bsonx::Context::root(), &operator).unwrap().query(&engine).unwrap();
        let highlight: Highlight = bson::deserialize_from_document(bson::doc! {"path": [{"wildcard": "*"}]}).unwrap();
        let highlighter = Highlighter::new(&highlight, &engine, &operator, &query, None, true).unwrap();
        let sources = highlighter.explain().get_document("offsetSources").unwrap().clone();
        assert_eq!(sources, bson::doc! {"$type:string/b": "analysis", "$type:string/s": "postings"});
    }
}
