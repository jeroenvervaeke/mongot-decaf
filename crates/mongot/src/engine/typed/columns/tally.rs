//! The strings of many documents counted at once, for a string facet.

use super::{Column, PartReader, Reader, strings};
use crate::engine::DocId;

impl Reader<'_> {
    /// Adds one at each ordinal of [`Reader::strings`] that a document has, once per document.
    /// The documents come in increasing order, so that each segment is looked up once.
    pub fn tally_strings(&self, docs: impl Iterator<Item = DocId>, counts: &mut [i64]) {
        let mut parts = self.parts.iter().peekable();
        let mut current: Option<(&PartReader<'_>, Option<&Column>)> = None;
        let mut seen = Vec::new();
        for doc in docs {
            while let Some(part) = parts.next_if(|part| part.base <= doc) {
                current = Some((part, strings(part.columns)));
            }
            let Some((part, Some(column))) = current else {
                continue;
            };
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

fn add(counts: &mut [i64], before: usize, key: i64) {
    if let Some(count) = usize::try_from(key).ok().and_then(|key| counts.get_mut(before + key)) {
        *count += 1;
    }
}
