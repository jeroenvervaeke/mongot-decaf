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

/// Combines one window of a bit set that covers a whole segment into `mask`, word by word, without
/// copying the window first. Words past the end of the bit set are 0.
pub fn combine_window(mask: &mut Mask, bits: &[u64], window: usize, with: impl Fn(u64, u64) -> u64) {
    let words = bits.get(window * WORDS..).unwrap_or_default();
    match words.get(..WORDS).and_then(|words| <&Mask>::try_from(words).ok()) {
        Some(words) => combine(mask, words, with),
        None => mask.iter_mut().zip(words.iter().chain(std::iter::repeat(&0))).for_each(|(word, own)| *word = with(*word, *own)),
    }
}

/// Keeps the bits of `mask` whose places `keep` holds.
pub fn retain(mask: &mut Mask, keep: impl Fn(usize) -> bool) {
    for (first, word) in (0..).step_by(64).zip(mask.iter_mut()) {
        let mut rest = *word;
        while rest != 0 {
            let bit = rest.trailing_zeros();
            if !keep(first + at(bit)) {
                *word &= !(1 << bit);
            }
            rest &= rest - 1;
        }
    }
}

/// The places of the bits that are set, in ascending order.
pub fn slots(words: &[u64]) -> Slots<'_> {
    Slots { words: words.iter(), next: 0, first: 0, word: 0 }
}

/// The iterator of [`slots`]. A window has 64 words and most are often empty, so it passes over
/// those in a tight loop.
#[derive(Clone)]
pub struct Slots<'a> {
    words: std::slice::Iter<'a, u64>,
    /// The place of the first bit of the next word, and of the current one.
    next: usize,
    first: usize,
    /// The bits of the current word that are still to come.
    word: u64,
}

impl Iterator for Slots<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        while self.word == 0 {
            self.word = *self.words.next()?;
            self.first = self.next;
            self.next += 64;
        }
        let bit = self.word.trailing_zeros();
        self.word &= self.word - 1;
        Some(self.first + at(bit))
    }
}

/// The rank of each document of a mask among those of the mask: the place of its score in a list
/// of only theirs.
pub struct Ranks<'a> {
    docs: &'a Mask,
    /// Per word, the documents in the words before it.
    before: [u32; WORDS],
}

impl<'a> Ranks<'a> {
    pub fn new(docs: &'a Mask) -> Self {
        let mut before = [0; WORDS];
        let mut sum = 0;
        for (own, word) in before.iter_mut().zip(docs) {
            *own = sum;
            sum += word.count_ones();
        }
        Self { docs, before }
    }

    pub fn docs(&self) -> &'a Mask {
        self.docs
    }

    /// The number of documents.
    pub fn len(&self) -> usize {
        let (before, last) = (self.before.last().copied().unwrap_or_default(), self.docs.last().copied().unwrap_or_default());
        at(before + last.count_ones())
    }

    /// The rank of a document, if the mask has it.
    pub fn of(&self, slot: usize) -> Option<usize> {
        let (word, before) = (self.docs.get(slot / 64)?, self.before.get(slot / 64)?);
        let below = (1_u64 << (slot % 64)) - 1;
        (word >> (slot % 64) & 1 == 1).then(|| at(before + (word & below).count_ones()))
    }
}

/// A bit set for `len` documents without any document in it.
pub fn bit_set(len: usize) -> Vec<u64> {
    vec![0; len.div_ceil(64)]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The places of the set bits, in order, also of the first and the last bit of a word and
    /// after empty words.
    #[rstest::rstest]
    #[case::nothing(vec![], vec![])]
    #[case::empty_words(vec![0, 0], vec![])]
    #[case::first_and_last_bit(vec![1 | 1 << 63], vec![0, 63])]
    #[case::after_empty_words(vec![0, 0b101, 0, 1 << 63], vec![64, 66, 255])]
    #[case::every_bit(vec![u64::MAX], (0..64).collect())]
    fn slots_are_the_places_of_the_set_bits(#[case] words: Vec<u64>, #[case] expected: Vec<usize>) {
        assert_eq!(slots(&words).collect::<Vec<_>>(), expected);
        let mut found = bit_set(words.len() * 64);
        expected.iter().for_each(|slot| insert(&mut found, *slot));
        assert_eq!(found, words);
    }

    /// The rank of each document is its place among the slots of the mask, and other documents
    /// have none.
    #[test]
    fn the_rank_of_a_document_is_its_place_among_the_slots() {
        let mut docs = EMPTY;
        [0, 63, 64, 200, 4095].iter().for_each(|slot| insert(&mut docs, *slot));
        let ranks = Ranks::new(&docs);
        assert_eq!(ranks.len(), 5);
        assert_eq!(slots(&docs).map(|slot| ranks.of(slot)).collect::<Vec<_>>(), (0..5).map(Some).collect::<Vec<_>>());
        assert_eq!([1, 65, 4094].map(|slot| ranks.of(slot)), [None; 3]);
    }
}
