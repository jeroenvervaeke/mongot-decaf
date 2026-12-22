//! The unit queries are evaluated in: a window of 4096 neighbouring documents, with one bit per
//! document. Combining clauses is then arithmetic on 64 words.

use super::DocId;

/// Documents per window.
pub const WINDOW: usize = 4096;
/// Words per window.
pub const WORDS: usize = WINDOW / 64;

/// One bit per document of a window.
pub type Mask = [u64; WORDS];

pub const EMPTY: Mask = [0; WORDS];
pub const FULL: Mask = [u64::MAX; WORDS];

/// A document number as an index.
pub fn at(number: u32) -> usize {
    usize::try_from(number).unwrap_or(usize::MAX)
}

/// An index as a document number or another 32-bit count. A segment is far smaller than that.
pub fn narrow(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// The window a document is in, and its place in the window.
pub fn split(doc: DocId) -> (usize, usize) {
    (at(doc) / WINDOW, at(doc) % WINDOW)
}

pub fn contains(words: &[u64], slot: usize) -> bool {
    words.get(slot / 64).is_some_and(|word| word >> (slot % 64) & 1 == 1)
}

pub fn insert(words: &mut [u64], slot: usize) {
    if let Some(word) = words.get_mut(slot / 64) {
        *word |= 1 << (slot % 64);
    }
}

pub fn is_empty(mask: &Mask) -> bool {
    mask.iter().all(|word| *word == 0)
}

pub fn count(words: &[u64]) -> usize {
    words.iter().map(|word| at(word.count_ones())).sum()
}

/// Combines `other` into `mask`, word by word.
pub fn combine(mask: &mut Mask, other: &Mask, with: impl Fn(u64, u64) -> u64) {
    mask.iter_mut().zip(other).for_each(|(word, other)| *word = with(*word, *other));
}

/// The places of the bits that are set, in ascending order.
pub fn slots(words: &[u64]) -> impl Iterator<Item = usize> {
    (0..).step_by(64).zip(words).flat_map(|(first, word)| {
        let rest = |word: &u64| Some(word & (word - 1)).filter(|rest| *rest != 0);
        std::iter::successors(Some(*word).filter(|word| *word != 0), rest).map(move |word| first + at(word.trailing_zeros()))
    })
}

/// The words of one window of a bit set that covers a whole segment.
pub fn window_of(bits: &[u64], window: usize) -> Mask {
    let mut mask = EMPTY;
    let words = bits.get(window * WORDS..).unwrap_or_default();
    mask.iter_mut().zip(words).for_each(|(word, own)| *word = *own);
    mask
}

/// A bit set for `len` documents without any document in it.
pub fn bit_set(len: usize) -> Vec<u64> {
    vec![0; len.div_ceil(64)]
}
