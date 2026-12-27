//! One inverted field of a segment, packed into flat columns: a sorted dictionary, and per term
//! the documents, the frequencies, the positions and what the best scores can be.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

use super::DocId;
use super::norms::Norms;
use super::positions::{Positions, skip};
use super::window::{EMPTY, FULL, Mask, WINDOW, WORDS, at, contains, insert, narrow, split};
use serde::{Deserialize, Serialize};

/// A window in which a term has more documents than this keeps them as bits.
const DENSE: usize = WINDOW / 16;
/// A term with fewer documents per window than this keeps a plain list.
const SPARSE: usize = 8;
/// Postings per entry point into the positions.
pub const BLOCK: usize = 128;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Field {
    /// The terms one after the other, in order, and where each one ends.
    text: String,
    ends: Vec<u32>,
    lists: Vec<List>,
    /// The documents of the terms that are in few of them.
    sparse: Vec<DocId>,
    /// The documents of the other terms, per window.
    chunks: Vec<Chunk>,
    near: Vec<u16>,
    bits: Vec<u64>,
    /// The frequency of the term in each document; 255 and more are in `large`.
    freqs: Vec<u8>,
    #[serde(serialize_with = "super::saved::sorted")]
    large: HashMap<usize, u32>,
    /// The distances between the positions of a term in a document, as LEB128 numbers.
    positions: Vec<u8>,
    blocks: Vec<u32>,
    /// Per chunk, the pairs of frequency and norm that no other pair of the chunk beats in both.
    peaks: Vec<(u8, u8)>,
    pub norms: Norms,
    /// The number of documents in the segment.
    docs: usize,
    /// Documents with at least one term in this field, deleted ones included.
    pub doc_count: usize,
    pub sum_total_term_freq: u64,
}

/// Where the columns hold the postings of a term.
#[derive(Debug, Serialize, Deserialize)]
struct List {
    /// The first entry in `sparse`, or in `chunks`.
    docs: usize,
    /// 0 for a sparse list.
    chunks: usize,
    postings: usize,
    len: usize,
    blocks: usize,
    positions: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct Chunk {
    window: u32,
    /// The first entry in `bits` or `near`, the latter for up to `DENSE` documents.
    docs: u32,
    /// The first posting, counted from the first one of the term.
    first: u32,
    peaks: u32,
}

/// The documents of a term in one window.
enum Slots<'a> {
    Far(&'a [DocId]),
    Near(&'a [u16]),
    Bits(&'a [u64]),
}

impl Field {
    /// A field without terms yet, for the encoded length of the field in every document of the
    /// segment, 0 for a document without it.
    pub fn new(norms: Vec<u8>) -> Self {
        let (docs, doc_count) = (norms.len(), norms.iter().filter(|norm| **norm > 0).count());
        Self { docs, doc_count, norms: Norms::new(norms), ..Self::default() }
    }

    /// Adds a term that comes after every other term. `postings` has the documents with the
    /// frequency in each, and `positions` the encoded positions of all of them.
    pub fn push(&mut self, term: &str, postings: &[(DocId, u32)], positions: &[u8]) {
        self.text.push_str(term);
        self.ends.push(narrow(self.text.len()));
        let windows = self.docs.div_ceil(WINDOW);
        let mut list = List {
            docs: self.sparse.len(),
            chunks: 0,
            postings: self.freqs.len(),
            len: postings.len(),
            blocks: self.blocks.len(),
            positions: self.positions.len(),
        };
        let mut offset = 0;
        for block in postings.chunks(BLOCK) {
            self.blocks.push(narrow(offset));
            let count = block.iter().map(|(_, freq)| at(*freq)).sum();
            offset += skip(positions.get(offset..).unwrap_or_default(), count);
        }
        self.positions.extend_from_slice(positions);
        for (_, freq) in postings {
            let short = u8::try_from(*freq).unwrap_or(u8::MAX);
            if short == u8::MAX {
                self.large.insert(self.freqs.len(), *freq);
            }
            self.freqs.push(short);
            self.sum_total_term_freq += u64::from(*freq);
        }
        if postings.len() < SPARSE * windows {
            self.sparse.extend(postings.iter().map(|(doc, _)| doc));
        } else {
            list.docs = self.chunks.len();
            let mut first = 0;
            for chunk in postings.chunk_by(|a, b| split(a.0).0 == split(b.0).0) {
                self.push_chunk(chunk, first);
                first += chunk.len();
            }
            list.chunks = self.chunks.len() - list.docs;
        }
        self.lists.push(list);
    }

    fn push_chunk(&mut self, postings: &[(DocId, u32)], first: usize) {
        let window = postings.first().map_or(0, |(doc, _)| split(*doc).0);
        let slots = postings.iter().map(|(doc, _)| split(*doc).1);
        let dense = postings.len() > DENSE;
        let docs = narrow(if dense { self.bits.len() } else { self.near.len() });
        self.chunks.push(Chunk { window: narrow(window), docs, first: narrow(first), peaks: narrow(self.peaks.len()) });
        if dense {
            let mut mask = EMPTY;
            slots.for_each(|slot| insert(&mut mask, slot));
            self.bits.extend(mask);
        } else {
            self.near.extend(slots.filter_map(|slot| u16::try_from(slot).ok()));
        }
        // A short field and a high frequency both raise a score. From the highest frequency
        // down, a pair only counts if its norm is below all the norms before it.
        let mut shortest = [u8::MAX; 256];
        for (doc, freq) in postings {
            let norm = self.norms.get(*doc);
            if let Some(least) = shortest.get_mut(at(*freq).min(255)) {
                *least = norm.min(*least);
            }
        }
        let mut least = u8::MAX;
        for (freq, norm) in (0..=u8::MAX).zip(shortest).rev() {
            if norm < least {
                least = norm;
                self.peaks.push((freq, norm));
            }
        }
        if least == u8::MAX {
            self.peaks.push((u8::MAX, u8::MAX));
        }
    }

    /// Gives back the memory that growing left over.
    pub fn shrink(&mut self) {
        self.text.shrink_to_fit();
        self.ends.shrink_to_fit();
        self.lists.shrink_to_fit();
        self.sparse.shrink_to_fit();
        self.chunks.shrink_to_fit();
        self.near.shrink_to_fit();
        self.bits.shrink_to_fit();
        self.freqs.shrink_to_fit();
        self.positions.shrink_to_fit();
        self.blocks.shrink_to_fit();
        self.peaks.shrink_to_fit();
    }

    /// The number of terms.
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    /// The term with a number, in the order of the terms.
    pub fn name(&self, term: usize) -> Option<&str> {
        let start = term.checked_sub(1).and_then(|before| self.ends.get(before)).map_or(0, |end| at(*end));
        self.text.get(start..at(*self.ends.get(term)?))
    }

    /// Whether `term` lies between the first and the last term.
    pub fn spans(&self, term: &str) -> bool {
        let last = self.len().checked_sub(1).and_then(|last| self.name(last));
        self.name(0).is_some_and(|first| first <= term) && last.is_some_and(|last| term <= last)
    }

    /// The number of the first term from `from` on.
    pub fn seek(&self, from: &str) -> usize {
        self.partition(0, self.len(), |name| name < from)
    }

    /// The number of the first term after `term` that does not start with `prefix`, as `term` does.
    /// It is looked for close to `term` first.
    pub fn seek_past(&self, term: usize, prefix: &str) -> usize {
        let has_prefix = |name: &str| name.starts_with(prefix);
        let mut step = 1;
        while self.name(term + step).is_some_and(has_prefix) {
            step *= 2;
        }
        self.partition(term + step / 2, (term + step).min(self.len()), has_prefix)
    }

    /// The number of terms in front of `high` that are `before`, which all terms below `low` are.
    fn partition(&self, mut low: usize, mut high: usize, before: impl Fn(&str) -> bool) -> usize {
        while low < high {
            let middle = usize::midpoint(low, high);
            if self.name(middle).is_some_and(&before) { low = middle + 1 } else { high = middle }
        }
        low
    }

    pub fn find(&self, term: &str) -> Option<Term<'_>> {
        let number = self.seek(term);
        self.term(number).filter(|_| self.name(number) == Some(term))
    }

    pub fn term(&self, number: usize) -> Option<Term<'_>> {
        Some(Term { field: self, list: self.lists.get(number)? })
    }
}

/// The postings of one term.
#[derive(Debug, Clone, Copy)]
pub struct Term<'a> {
    field: &'a Field,
    list: &'a List,
}

impl<'a> Term<'a> {
    /// The number of documents the term is in, deleted ones included.
    pub fn doc_freq(self) -> usize {
        self.list.len
    }

    /// The norms of the documents in a window.
    pub fn norms(self, window: usize) -> Cow<'a, [u8]> {
        self.field.norms.window(window)
    }

    pub fn freq(self, posting: usize) -> u32 {
        let posting = self.list.postings + posting;
        match self.field.freqs.get(posting) {
            Some(&u8::MAX) => self.field.large.get(&posting).copied().unwrap_or_default(),
            freq => freq.copied().map_or(0, u32::from),
        }
    }

    /// The sum of the frequencies of a range of postings.
    pub fn freq_total(self, postings: Range<usize>) -> usize {
        let freqs = self.field.freqs.get(self.list.postings + postings.start..self.list.postings + postings.end).unwrap_or_default();
        let (total, most) = freqs.iter().fold((0, 0), |(total, most), freq| (total + u32::from(*freq), most.max(*freq)));
        if most == u8::MAX {
            return postings.map(|posting| at(self.freq(posting))).sum();
        }
        at(total)
    }

    /// Visits every document of the segment that has the term, with each of its positions.
    pub fn positions(self, mut visit: impl FnMut(DocId, u32)) {
        let mut positions = Positions::new(self);
        for window in 0..self.field.docs.div_ceil(WINDOW) {
            self.each(window, &FULL, 0, |slot, posting| {
                positions.read(posting, |position| visit(narrow(window * WINDOW + slot), position));
            });
        }
    }

    /// How often a document has the term, if it has it.
    pub fn freq_in(self, doc: DocId) -> Option<u32> {
        let (window, slot) = split(doc);
        let (mut only, mut found) = (EMPTY, None);
        insert(&mut only, slot);
        self.each(window, &only, 0, |_, posting| found = Some(self.freq(posting)));
        found
    }

    fn chunks(self) -> &'a [Chunk] {
        self.field.chunks.get(self.list.docs..self.list.docs + self.list.chunks).unwrap_or_default()
    }

    fn chunk(self, window: usize) -> Option<(usize, &'a Chunk)> {
        let chunks = self.chunks();
        // The windows of the chunks increase from 0, so a chunk of its own window sits at that place
        // when the term is in every window before it, as common terms are.
        if let Some(chunk) = chunks.get(window).filter(|chunk| at(chunk.window) == window) {
            return Some((window, chunk));
        }
        let index = chunks.partition_point(|chunk| at(chunk.window) < window);
        chunks.get(index).filter(|chunk| at(chunk.window) == window).map(|chunk| (index, chunk))
    }

    /// The number of documents per window that a term is in on average.
    pub fn density(self) -> usize {
        self.list.len / self.field.docs.div_ceil(WINDOW).max(1)
    }

    /// Visits every document of the term, as a window, a place in it and a posting.
    pub fn each_window(self, mut visit: impl FnMut(usize, usize, usize)) {
        if self.list.chunks == 0 {
            let docs = self.field.sparse.get(self.list.docs..self.list.docs + self.list.len).unwrap_or_default();
            return docs.iter().map(|doc| split(*doc)).enumerate().for_each(|(posting, (window, slot))| visit(window, slot, posting));
        }
        for window in self.chunks().iter().map(|chunk| at(chunk.window)) {
            self.each(window, &FULL, 0, |slot, posting| visit(window, slot, posting));
        }
    }

    /// The norm of a document.
    pub fn norm(self, doc: DocId) -> u8 {
        self.field.norms.get(doc)
    }

    /// The documents in a window and the first posting of those.
    fn slots(self, window: usize) -> (Slots<'a>, usize) {
        if self.list.chunks == 0 {
            let docs = self.field.sparse.get(self.list.docs..self.list.docs + self.list.len).unwrap_or_default();
            let first = docs.partition_point(|doc| split(*doc).0 < window);
            let own = docs.get(first..).unwrap_or_default();
            // These are a few in a window, so counting them is faster than a binary search.
            let len = own.iter().take_while(|doc| split(**doc).0 == window).count();
            return (Slots::Far(own.get(..len).unwrap_or_default()), first);
        }
        let Some((index, chunk)) = self.chunk(window) else {
            return (Slots::Near(&[]), 0);
        };
        let (first, docs) = (at(chunk.first), at(chunk.docs));
        let len = self.chunks().get(index + 1).map_or(self.list.len, |next| at(next.first)) - first;
        let slots = if len > DENSE {
            Slots::Bits(self.field.bits.get(docs..docs + WORDS).unwrap_or_default())
        } else {
            Slots::Near(self.field.near.get(docs..docs + len).unwrap_or_default())
        };
        (slots, first)
    }

    /// Adds the documents in a window that `accept` has to `found`.
    pub fn docs(self, window: usize, accept: &Mask, found: &mut Mask) {
        // The bit of each document is taken from `accept`, which costs no branch per document.
        let mut keep = |slot: usize| {
            if let (Some(found), Some(accept)) = (found.get_mut(slot / 64), accept.get(slot / 64)) {
                *found |= accept & 1 << (slot % 64);
            }
        };
        match self.slots(window).0 {
            Slots::Bits(bits) => found.iter_mut().zip(bits).zip(accept).for_each(|((found, bits), accept)| *found |= bits & accept),
            Slots::Near(slots) => slots.iter().for_each(|slot| keep(usize::from(*slot))),
            Slots::Far(docs) => docs.iter().for_each(|doc| keep(split(*doc).1)),
        }
    }

    /// Adds every document to a bit set of the whole segment.
    pub fn all_docs(self, found: &mut [u64]) {
        if self.list.chunks == 0 {
            let docs = self.field.sparse.get(self.list.docs..self.list.docs + self.list.len).unwrap_or_default();
            return docs.iter().for_each(|doc| insert(found, at(*doc)));
        }
        for chunk in self.chunks() {
            let window = at(chunk.window);
            let mut own = EMPTY;
            self.docs(window, &FULL, &mut own);
            found.iter_mut().skip(window * WORDS).zip(own).for_each(|(found, own)| *found |= own);
        }
    }

    /// Visits the documents in a window that `accept` has, as a place in the window and a
    /// posting. Documents with a frequency below `least` may be left out.
    pub fn each(self, window: usize, accept: &Mask, least: u8, mut visit: impl FnMut(usize, usize)) {
        let (slots, first) = self.slots(window);
        match slots {
            Slots::Far(docs) => {
                let slots = docs.iter().map(|doc| split(*doc).1).zip(first..);
                slots.filter(|(slot, _)| contains(accept, *slot)).for_each(|(slot, posting)| visit(slot, posting));
            }
            Slots::Near(slots) => {
                let slots = slots.iter().map(|slot| usize::from(*slot)).zip(first..);
                slots.filter(|(slot, _)| contains(accept, *slot)).for_each(|(slot, posting)| visit(slot, posting));
            }
            Slots::Bits(words) => {
                let mut posting = first;
                for ((start, word), accept) in (0..).step_by(64).zip(words).zip(accept) {
                    let len = at(word.count_ones());
                    let mut wanted = word & accept;
                    if least > 1 && wanted != 0 {
                        let from = self.list.postings + posting;
                        let freqs = self.field.freqs.get(from..from + len).unwrap_or_default();
                        if freqs.iter().copied().fold(0, u8::max) < least {
                            wanted = 0;
                        }
                    }
                    let all = wanted == *word;
                    let mut next = posting;
                    while wanted != 0 {
                        let bit = wanted.trailing_zeros();
                        if !all {
                            next = posting + at((word & !(u64::MAX << bit)).count_ones());
                        }
                        visit(start + at(bit), next);
                        next += 1;
                        wanted &= wanted - 1;
                    }
                    posting += len;
                }
            }
        }
    }

    /// The pairs of frequency and norm in a window that no other pair beats in both, the
    /// highest frequency first. `None` when the term has few documents per window.
    pub fn peaks(self, window: usize) -> Option<&'a [(u8, u8)]> {
        if self.list.chunks == 0 {
            return None;
        }
        let Some((index, chunk)) = self.chunk(window) else {
            return Some(&[]);
        };
        let end = self.field.chunks.get(self.list.docs + index + 1).map_or(self.field.peaks.len(), |next| at(next.peaks));
        self.field.peaks.get(at(chunk.peaks)..end)
    }

    /// Appends every posting, with the encoded positions of the documents that `keep` maps to
    /// a new number.
    pub fn copy(self, keep: impl Fn(DocId) -> Option<DocId>, postings: &mut Vec<(DocId, u32)>, positions: &mut Vec<u8>) {
        let mut rest = self.encoded_positions();
        for window in 0..self.field.docs.div_ceil(WINDOW) {
            self.each(window, &FULL, 0, |slot, posting| {
                let freq = self.freq(posting);
                let (own, others) = rest.split_at_checked(skip(rest, at(freq))).unwrap_or_default();
                rest = others;
                if let Some(doc) = keep(narrow(window * WINDOW + slot)) {
                    postings.push((doc, freq));
                    positions.extend_from_slice(own);
                }
            });
        }
    }

    /// The encoded positions of the term in all its documents.
    pub fn encoded_positions(self) -> &'a [u8] {
        self.field.positions.get(self.list.positions..).unwrap_or_default()
    }

    /// Where the positions of a block of postings start in `encoded_positions`.
    pub fn block_start(self, block: usize) -> usize {
        self.field.blocks.get(self.list.blocks + block).map_or(0, |start| at(*start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chunk of a window is the one a search of the windows finds, whether or not the term is
    /// in every window before it.
    #[rstest::rstest]
    #[case::every_window(&[0, 1, 2, 3, 4])]
    #[case::not_the_first(&[1, 2, 4])]
    #[case::a_gap(&[0, 2, 3, 4])]
    #[case::only_the_last(&[4])]
    fn a_window_has_the_chunk_of_that_window(#[case] windows: &[usize]) {
        let mut field = Field::new(vec![1; 5 * WINDOW]);
        let postings: Vec<(DocId, u32)> =
            windows.iter().flat_map(|window| (0..50).map(move |slot| (narrow(window * WINDOW + slot * 7), 1))).collect();
        field.push("term", &postings, &[]);
        let term = field.find("term").unwrap();
        for window in 0..6 {
            let searched = term.chunks().iter().position(|chunk| at(chunk.window) == window);
            assert_eq!(term.chunk(window).map(|(index, chunk)| (index, at(chunk.window))), searched.map(|index| (index, window)));
        }
    }

    /// The documents of a window among those accepted are the ones `each` visits, for every way a
    /// term keeps the documents of a window.
    #[rstest::rstest]
    #[case::few_in_the_field(5, 1)]
    #[case::few_per_window(200, 13)]
    #[case::many_per_window(3000, 1)]
    fn the_documents_of_a_window_are_those_each_visits(#[case] len: usize, #[case] step: usize) {
        let mut field = Field::new(vec![1; 3 * WINDOW]);
        let postings: Vec<(DocId, u32)> =
            (0..len).map(|n| (narrow(WINDOW + n * step % WINDOW), 1)).collect::<std::collections::BTreeMap<_, _>>().into_iter().collect();
        field.push("term", &postings, &[]);
        let term = field.find("term").unwrap();
        let accepts = [FULL, EMPTY, std::array::from_fn(|word| 0x9249_2492_4924_9249_u64.rotate_left(u32::try_from(word).unwrap()))];
        for (window, accept) in (0..3).flat_map(|window| accepts.iter().map(move |accept| (window, accept))) {
            let (mut found, mut visited) = ([1 << 63; WORDS], [1 << 63; WORDS]);
            term.docs(window, accept, &mut found);
            term.each(window, accept, 0, |slot, _| insert(&mut visited, slot));
            assert_eq!(found, visited);
        }
    }
}
