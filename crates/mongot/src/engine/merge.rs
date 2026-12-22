//! Makes one segment of several, so that a query has few to read. The order of the documents
//! stays the same.

use std::collections::BTreeSet;
use std::sync::Arc;

use rayon::prelude::*;

use super::field::Field;
use super::mappings::Definition;
use super::order::Order;
use super::positions::skip;
use super::segment::{Embedded, Part, Segment};
use super::window::{at, narrow, slots};
use super::{DocId, Engine, typed};

/// The newest segments are left alone while there are fewer of them than `FEW_SEGMENTS`, with
/// fewer documents in all than `SMALL`.
const FEW_SEGMENTS: usize = 8;
const SMALL: usize = 1000;
/// A segment with more documents than this is not merged any more.
const LARGE: usize = 1 << 19;
/// Deleted documents stay in the segments, and in the statistics, until more than this percentage
/// of all documents are deleted (Lucene's `TieredMergePolicy.deletesPctAllowed`). Then a merge
/// removes them.
const DELETES_PCT_ALLOWED: f64 = 20.0;

/// Neighbouring segments that should become one.
#[derive(Debug)]
pub struct Merge {
    sources: Vec<Part>,
    definition: Arc<Definition>,
    /// The documents of the index, counting deleted ones.
    total: usize,
    /// Whether the merged segment leaves out the deleted documents.
    expunge: bool,
}

/// The segment that replaces others, and the new number per document of each of those.
pub struct Merged {
    sources: Vec<Part>,
    numbers: Vec<Vec<Option<DocId>>>,
    part: Part,
}

impl Engine {
    /// The merge that the index needs most, if any: of the segments with their deleted documents
    /// left out, when too many are deleted, or of a segment with the newer ones, when those have
    /// more documents together. Without any, every segment is at least as large as all newer ones,
    /// so there are few.
    pub fn next_merge(&self) -> Option<Merge> {
        let total = self.parts.iter().map(|part| part.segment.len()).sum();
        let merge = |sources, expunge| Merge { sources, definition: self.definition.clone(), total, expunge };
        let deleted: usize = self.parts.iter().map(deleted_docs).sum();
        if deleted > allowed_deletions(total) {
            // A large segment with few deletions of its own stays as it is, as in `findMerges`.
            let kept = |part: &&Part| part.segment.len() >= LARGE && deleted_docs(part) <= allowed_deletions(part.segment.len());
            return Some(merge(self.parts.iter().filter(|part| !kept(part)).cloned().collect(), true));
        }
        let (mut newer, mut from) = (0, None);
        for (first, part) in self.parts.iter().enumerate().rev().take_while(|(_, part)| part.segment.len() < LARGE) {
            let outgrown = part.segment.len() < newer;
            newer += part.segment.len();
            if outgrown && (newer >= SMALL || self.parts.len() - first >= FEW_SEGMENTS) {
                from = Some(first);
            }
        }
        from.map(|first| merge(self.parts.iter().skip(first).cloned().collect(), false))
    }

    /// Puts a merged segment in the place of its sources. Documents that were deleted from the
    /// sources during the merge are deleted from it too. Gives back the sources, because freeing
    /// them takes time that the caller need not spend with the index locked.
    pub fn install(&mut self, merged: Merged) -> Vec<Part> {
        let Merged { sources, numbers, mut part } = merged;
        let is_source = |own: &Part| sources.iter().any(|source| Arc::ptr_eq(&own.segment, &source.segment));
        let Some(first) = self.parts.iter().position(is_source) else {
            return sources;
        };
        for (source, numbers) in sources.iter().zip(numbers) {
            // A source that is gone had all its documents deleted.
            let now = self.parts.iter().find(|own| Arc::ptr_eq(&own.segment, &source.segment));
            let now = now.map_or(&source.segment.roots, |own| &*own.deleted);
            let deleted: Vec<u64> = now.iter().zip(source.deleted.iter()).map(|(now, then)| now & !then).collect();
            slots(&deleted).filter_map(|doc| *numbers.get(doc)?).for_each(|doc| part.delete(doc));
        }
        self.parts.retain(|own| !is_source(own));
        self.parts.insert(first, part);
        self.drop_deleted();
        sources
    }
}

impl Merge {
    /// The share of the documents of the index that the merge rewrites.
    #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "a share needs no exact counts")]
    pub fn share(&self) -> f64 {
        let rewritten: usize = self.sources.iter().map(|part| part.segment.len()).sum();
        rewritten as f64 / self.total.max(1) as f64
    }

    /// Makes one segment of the sources. This takes long, and does not need the index.
    pub fn run(self) -> Merged {
        let Self { sources, definition, expunge, .. } = self;
        let _running = crate::metrics::merges::Running::start(sources.len(), sources.iter().map(|part| part.segment.len()).sum());
        let kept = |part: &Part, doc: DocId| !expunge || part.is_live(doc);
        // The documents in their new order, each as its source and its number there.
        let mut places: Vec<(usize, DocId)> = Vec::new();
        for (index, part) in sources.iter().enumerate() {
            places.extend((0..narrow(part.segment.len())).filter(|doc| kept(part, *doc)).map(|doc| (index, doc)));
        }
        if let Some(order) = &definition.order {
            places = ordered(order, &definition, &sources, &places);
        }
        let mut numbers: Vec<Vec<Option<DocId>>> = sources.iter().map(|part| vec![None; part.segment.len()]).collect();
        let mut segment = Segment::default();
        for (number, (index, doc)) in (0..).zip(&places) {
            numbers.get_mut(*index).and_then(|numbers| numbers.get_mut(at(*doc))).into_iter().for_each(|own| *own = Some(number));
            if let Some(Part { segment: source, .. }) = sources.get(*index) {
                segment.ids.push(source.ids.get(at(*doc)).cloned().flatten());
                segment.serials.extend(source.serials.get(at(*doc)));
                segment.stored.extend(source.stored.get(at(*doc)).cloned());
                segment.sources.push(&source.sources.bytes(*doc).unwrap_or_default());
            }
        }
        let number = |source: usize, doc: DocId| numbers.get(source).and_then(|numbers| *numbers.get(at(doc))?);
        let mut typed = typed::Draft::default();
        let mut names = BTreeSet::new();
        for (index, Part { segment: source, .. }) in sources.iter().enumerate() {
            let embedded = source.embedded.iter().filter_map(|(doc, embedded)| {
                let parent = number(index, embedded.parent)?;
                Some((number(index, *doc)?, Embedded { path: embedded.path.clone(), parent }))
            });
            segment.embedded.extend(embedded);
            typed.copy(&source.typed, |doc| number(index, doc));
            names.extend(source.fields.keys());
        }
        segment.index_ids();
        segment.index_serials();
        segment.sources.finish();
        let docs = segment.len();
        let (typed, fields) = rayon::join(
            || typed.columns(docs),
            || {
                let merged = names.into_par_iter().map(|name| {
                    let fields = sources.iter().map(|source| source.segment.fields.get(name)).collect::<Vec<_>>();
                    (name.clone(), merge_field(&fields, &number, docs))
                });
                merged.collect()
            },
        );
        (segment.typed, segment.fields) = (typed, fields);
        let mut part = Part::new(segment);
        for (source, numbers) in sources.iter().zip(&numbers) {
            slots(&source.deleted).filter_map(|doc| *numbers.get(doc)?).for_each(|doc| part.delete(doc));
        }
        Merged { sources, numbers, part }
    }
}

/// The deleted documents of a part, the embedded documents of deleted roots included, as Lucene
/// counts the documents of a deleted block.
fn deleted_docs(part: &Part) -> usize {
    if part.deletions == 0 || part.segment.embedded.is_empty() {
        return part.deletions;
    }
    (0..narrow(part.segment.len())).filter(|doc| !part.is_live(*doc)).count()
}

/// The most deleted documents that `total` documents may hold, with Java's arithmetic:
/// `(int) (deletesPctAllowed * totalMaxDoc / 100)`.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::as_conversions,
    reason = "Lucene computes it in doubles and truncates"
)]
fn allowed_deletions(total: usize) -> usize {
    (DELETES_PCT_ALLOWED * total as f64 / 100.0) as usize
}

/// The documents in the order of an index sort. The embedded documents follow their root document.
fn ordered(order: &Order, definition: &Definition, sources: &[Part], places: &[(usize, DocId)]) -> Vec<(usize, DocId)> {
    let is_embedded = |(index, doc): &(usize, DocId)| sources.get(*index).is_some_and(|part| part.segment.embedded.contains_key(doc));
    let document = |(index, doc): &(usize, DocId)| sources.get(*index)?.segment.sources.document(*doc);
    let families: Vec<&[(usize, DocId)]> = places.chunk_by(|_, next| is_embedded(next)).collect();
    let place =
        |family: &&[(usize, DocId)]| family.first().and_then(document).map(|root| order.place(definition, &root)).unwrap_or_default();
    let mut placed: Vec<_> = families.par_iter().map(|family| (place(family), *family)).collect();
    placed.sort_by(|(a, _), (b, _)| order.compare(a, b));
    placed.into_iter().flat_map(|(_, family)| family).copied().collect()
}

/// The field of the sources that have it as one, for the documents that get a `number`.
fn merge_field(sources: &[Option<&Field>], number: &impl Fn(usize, DocId) -> Option<DocId>, docs: usize) -> Field {
    let mut norms = vec![0; docs];
    let mut cursors = Vec::new();
    for (index, field) in sources.iter().enumerate().filter_map(|(index, field)| Some((index, (*field)?))) {
        for (doc, norm) in field.norms.iter() {
            if let Some(own) = number(index, doc).and_then(|doc| norms.get_mut(at(doc))) {
                *own = norm;
            }
        }
        cursors.push((index, field, 0));
    }
    let mut merged = Field::new(norms);
    let (mut postings, mut positions) = (Vec::new(), Vec::new());
    while let Some(term) = cursors.iter().filter_map(|(_, field, next)| field.name(*next)).min() {
        postings.clear();
        positions.clear();
        for (index, field, next) in &mut cursors {
            if field.name(*next) == Some(term) {
                field.term(*next).into_iter().for_each(|term| term.copy(|doc| number(*index, doc), &mut postings, &mut positions));
                *next += 1;
            }
        }
        if !postings.is_sorted_by_key(|(doc, _)| *doc) {
            (postings, positions) = sorted(&postings, &positions);
        }
        if !postings.is_empty() {
            merged.push(term, &postings, &positions);
        }
    }
    merged.shrink();
    merged
}

/// Postings in the order of their documents, with the encoded positions of each.
fn sorted(postings: &[(DocId, u32)], positions: &[u8]) -> (Vec<(DocId, u32)>, Vec<u8>) {
    let (mut rest, mut entries) = (positions, Vec::with_capacity(postings.len()));
    for (doc, freq) in postings {
        let (own, others) = rest.split_at_checked(skip(rest, at(*freq))).unwrap_or_default();
        rest = others;
        entries.push((*doc, *freq, own));
    }
    entries.sort_unstable_by_key(|(doc, ..)| *doc);
    (entries.iter().map(|(doc, freq, _)| (*doc, *freq)).collect(), entries.iter().flat_map(|(.., own)| *own).copied().collect())
}

#[cfg(test)]
mod tests {
    use bson::{Bson, Document, doc};

    use super::super::{FieldName, Query};
    use super::*;

    /// Deleted documents count in the statistics until more than 20 % of the documents are
    /// deleted (Lucene's `TieredMergePolicy`). The counts come from Java, with 20 documents of
    /// which `updated` are replaced in a second batch.
    #[rstest::rstest]
    #[case::at_the_limit(5, false)]
    #[case::over_the_limit(6, true)]
    #[case::half(10, true)]
    fn deleted_documents_leave_the_statistics_past_a_fifth(#[case] updated: i32, #[case] gone: bool) {
        let document = |id: i32, word: &str| doc! {"_id": id, "title": format!("{word}{id} heat")};
        let mut engine = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        engine.merge(vec![engine.analyze(&(0..20).map(|id| document(id, "w")).collect::<Vec<_>>())]);
        engine.merge(vec![engine.analyze(&(0..updated).map(|id| document(id, "new")).collect::<Vec<_>>())]);
        while let Some(merge) = engine.next_merge() {
            engine.install(merge.run());
        }
        let mut fresh = Engine::new("default", &doc! {"mappings": {"dynamic": true}});
        let live: Vec<Document> = (0..20).map(|id| document(id, if id < updated { "new" } else { "w" })).collect();
        fresh.merge(vec![fresh.analyze(&live)]);
        let sorted = |engine: &Engine| {
            let hits = Query::term(&FieldName::path("title"), "heat").run(engine);
            let mut found: Vec<_> = hits.iter().map(|(doc, score)| (engine.id_of(*doc).and_then(Bson::as_i32), score.to_bits())).collect();
            found.sort_unstable();
            found
        };
        assert_eq!(sorted(&engine) == sorted(&fresh), gone);
    }
}
