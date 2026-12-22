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

impl Column {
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

    use crate::engine::{Engine, Query};

    /// Counting many documents at once, across segments, with one, two equal, several or no
    /// strings, gives the counts of each document's strings on their own.
    #[test]
    fn a_tally_counts_as_the_strings_of_each_document() {
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": {"t": {"type": "token"}}}});
        let strings = |id: usize| -> Bson {
            let one = |n: usize| Bson::String(format!("s{}", n % 11));
            match id % 4 {
                0 => one(id),
                1 => vec![one(id), one(id)].into(),
                2 => vec![one(id), one(id + 3), one(id + 5)].into(),
                _ => Bson::Null,
            }
        };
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
