//! The norms of a field: the encoded length of the field in each document.

use std::borrow::Cow;

use super::DocId;
use super::window::{WINDOW, at, split};
use serde::{Deserialize, Serialize};

/// How many documents the list of a field in few documents takes the place of, per document.
const ENTRY_BYTES: usize = 5;

#[derive(Debug, Serialize, Deserialize)]
pub enum Norms {
    /// One per document of the segment, 0 for a document without the field.
    All(Vec<u8>),
    /// For a field in few documents: those documents in order, and the norm of each.
    Few(Vec<DocId>, Vec<u8>),
}

impl Norms {
    /// Keeps the norms of all documents of a segment in the form that takes less memory.
    pub fn new(all: Vec<u8>) -> Self {
        let own = || (0..).zip(&all).filter(|(_, norm)| **norm > 0);
        if own().count() * ENTRY_BYTES >= all.len() {
            return Self::All(all);
        }
        Self::Few(own().map(|(doc, _)| doc).collect(), own().map(|(_, norm)| *norm).collect())
    }

    /// The norm of a document, 0 without the field.
    pub fn get(&self, doc: DocId) -> u8 {
        let norm = match self {
            Self::All(norms) => norms.get(at(doc)),
            Self::Few(docs, norms) => docs.binary_search(&doc).ok().and_then(|entry| norms.get(entry)),
        };
        norm.copied().unwrap_or_default()
    }

    /// The norms of the documents in a window.
    pub fn window(&self, window: usize) -> Cow<'_, [u8]> {
        match self {
            Self::All(norms) => Cow::Borrowed(norms.get(window * WINDOW..).unwrap_or_default()),
            Self::Few(docs, norms) => {
                let first = docs.partition_point(|doc| split(*doc).0 < window);
                let mut own = vec![0; WINDOW];
                let entries = docs.iter().zip(norms).skip(first).take_while(|(doc, _)| split(**doc).0 == window);
                entries.for_each(|(doc, norm)| own.get_mut(split(*doc).1).into_iter().for_each(|own| *own = *norm));
                Cow::Owned(own)
            }
        }
    }

    /// The documents that have the field, each with its norm.
    pub fn iter(&self) -> impl Iterator<Item = (DocId, u8)> {
        let (all, few) = match self {
            Self::All(norms) => (norms.as_slice(), None),
            Self::Few(docs, norms) => (&[][..], Some(docs.iter().copied().zip(norms.iter().copied()))),
        };
        let all = (0..).zip(all.iter().copied()).filter(|(_, norm)| *norm > 0);
        all.chain(few.into_iter().flatten())
    }
}

impl Default for Norms {
    fn default() -> Self {
        Self::All(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::in_many(3)]
    #[case::in_few(700)]
    fn norms_read_back_in_both_forms(#[case] step: usize) {
        let all: Vec<u8> = (0..10_000).map(|doc| if doc % step == 1 { u8::try_from(doc % 250).unwrap() + 1 } else { 0 }).collect();
        let norms = Norms::new(all.clone());
        assert_eq!(matches!(norms, Norms::Few(..)), step > 100);
        assert!((0..10_000).zip(&all).all(|(doc, norm)| norms.get(doc) == *norm));
        for window in 0..3 {
            let own: Vec<u8> = norms.window(window).iter().copied().take(WINDOW).collect();
            let expected = &all[window * WINDOW..all.len().min((window + 1) * WINDOW)];
            assert_eq!(&own[..expected.len()], expected);
        }
        let listed: Vec<(DocId, u8)> = (0..).zip(all).filter(|(_, norm)| *norm > 0).collect();
        assert_eq!(norms.iter().collect::<Vec<_>>(), listed);
    }
}
