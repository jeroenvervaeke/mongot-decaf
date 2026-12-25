//! The strings of many documents counted at once, for a string facet.

use super::{Column, PartReader, Reader, strings};
use crate::engine::DocId;
use crate::engine::vector::kernels;
use crate::engine::window::at;

/// How many documents ahead the tally asks for the memory of one, so that it is in the cache by
/// the time the tally gets there.
const AHEAD: usize = 8;

impl Reader<'_> {
    /// Adds one at each ordinal of [`Reader::strings`] that a document has, once per document.
    /// The documents come in increasing order, so that each segment is looked up once.
    pub fn tally_strings(&self, docs: impl Iterator<Item = DocId> + Clone, counts: &mut [i64]) {
        if let Some(parts) = self.dense(Column::narrow_keys) {
            return tally_dense(&parts, docs, counts);
        }
        if let Some(parts) = self.dense(Column::keys_by_doc) {
            return tally_dense(&parts, docs, counts);
        }
        let mut ahead = docs.clone().skip(AHEAD);
        let mut parts = self.parts.iter().peekable();
        let mut current: Option<(&PartReader<'_>, Option<&Column>)> = None;
        let mut seen = Vec::new();
        for doc in docs {
            let next = ahead.next();
            while let Some(part) = parts.next_if(|part| part.base <= doc) {
                current = Some((part, strings(part.columns)));
            }
            let Some((part, Some(column))) = current else {
                continue;
            };
            if let Some(next) = next.and_then(|next| next.checked_sub(part.base)) {
                column.prefetch(next);
            }
            let keys = column.keys.get(column.entries(doc - part.base)).unwrap_or_default();
            if let [key] = keys {
                add(counts, part.ordinals, *key);
            } else {
                seen.clear();
                seen.extend_from_slice(keys);
                seen.sort_unstable();
                seen.dedup();
                seen.iter().for_each(|key| add(counts, part.ordinals, *key));
            }
        }
    }
}

/// A part whose documents up to the number of its keys each have one string: its first
/// document, the strings of the parts before it, and its keys in document order.
type Dense<'a, K> = (DocId, usize, &'a [K]);

impl<'a> Reader<'a> {
    /// The parts with the `keys` of their strings by document, if every part has them.
    fn dense<K>(&self, keys: impl Fn(&'a Column) -> Option<&'a [K]>) -> Option<Vec<Dense<'a, K>>> {
        let dense = |part: &PartReader<'a>| match strings(part.columns) {
            None => Some((part.base, part.ordinals, &[][..])),
            Some(column) => Some((part.base, part.ordinals, keys(column)?)),
        };
        self.parts.iter().map(dense).collect()
    }
}

/// [`Reader::tally_strings`] where a document is the place of its key. The documents come in
/// increasing order, which the memory prefetches well.
fn tally_dense<K: Copy + Into<i64>>(parts: &[Dense<'_, K>], docs: impl Iterator<Item = DocId>, counts: &mut [i64]) {
    let mut parts = parts.iter().peekable();
    let mut current = None;
    for doc in docs {
        while let Some(part) = parts.next_if(|(base, _, _)| *base <= doc) {
            current = Some(part);
        }
        if let Some((base, before, keys)) = current
            && let Some(key) = keys.get(at(doc - base))
        {
            add(counts, *before, (*key).into());
        }
    }
}

impl Column {
    /// [`Column::keys_by_doc`] in 16 bits, made at the first tally: a quarter of the memory to
    /// read, as Lucene packs the ordinals of its doc values.
    fn narrow_keys(&self) -> Option<&[u16]> {
        let narrow = || self.keys_by_doc()?.iter().map(|key| u16::try_from(*key).ok()).collect();
        self.narrow.get_or_init(narrow).as_deref()
    }

    /// Asks for the entry and the key of a document of a column where every document has one.
    fn prefetch(&self, doc: DocId) {
        kernels::prefetch(self.docs.get(at(doc)..=at(doc)).unwrap_or_default());
        kernels::prefetch(self.keys.get(at(doc)..=at(doc)).unwrap_or_default());
    }
}

fn add(counts: &mut [i64], before: usize, key: i64) {
    if let Some(count) = usize::try_from(key).ok().and_then(|key| counts.get_mut(before + key)) {
        *count += 1;
    }
}

#[cfg(test)]
mod tests {
    use bson::{Bson, Document, doc};
    use rstest::rstest;

    use crate::engine::{Engine, Query};

    fn one(n: usize) -> Bson {
        Bson::String(format!("s{}", n % 11))
    }

    /// One, two equal, several or no strings.
    fn mixed(id: usize) -> Bson {
        match id % 4 {
            0 => one(id),
            1 => vec![one(id), one(id)].into(),
            2 => vec![one(id), one(id + 3), one(id + 5)].into(),
            _ => Bson::Null,
        }
    }

    /// One string each, but for the last documents of a segment of 17.
    fn one_each_but_the_last(id: usize) -> Bson {
        if id % 17 < 15 { one(id) } else { Bson::Null }
    }

    /// Counting many documents at once, across segments, gives the counts of each document's
    /// strings on their own.
    #[rstest]
    fn a_tally_counts_as_the_strings_of_each_document(#[values(mixed, one_each_but_the_last)] strings: fn(usize) -> Bson) {
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": {"t": {"type": "token"}}}});
        let documents: Vec<Document> = (0..60).map(|id| doc! {"_id": i32::try_from(id).unwrap(), "t": strings(id)}).collect();
        let segments = documents.chunks(17).map(|chunk| engine.analyze(chunk)).collect();
        engine.merge(segments);
        let reader = engine.reader("t");
        let docs: Vec<_> = Query::MatchAll.run(&engine).into_iter().map(|(doc, _)| doc).filter(|doc| doc % 5 != 2).collect();
        let mut counts = vec![0; reader.ordinals()];
        reader.tally_strings(docs.iter().copied(), &mut counts);
        let mut each = vec![0; reader.ordinals()];
        for doc in &docs {
            let mut strings: Vec<usize> = reader.strings(*doc).collect();
            strings.sort_unstable();
            strings.dedup();
            strings.iter().for_each(|string| each[*string] += 1);
        }
        assert_eq!(counts, each);
        assert!(counts.iter().sum::<i64>() > 30);
    }
}
