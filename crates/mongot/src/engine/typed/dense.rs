//! A range or equality that checks the documents it is asked about, and a numeric range that
//! holds most of a column, read in document order rather than in value order.

use std::ops::RangeInclusive;

use super::Predicate;
use super::columns::{Column, Columns, Layout, Selected};
use super::numbers;
use crate::engine::DocId;
use crate::engine::window::at;

/// A predicate that checks the documents it is asked about, in place of finding them all: the doc
/// values side of `IndexOrDocValuesQuery`.
pub struct Checked<'a> {
    columns: &'a Columns,
    path: &'a str,
    predicate: &'a Predicate,
    keys: Vec<(&'a Column, RangeInclusive<i64>)>,
    /// Per range, the keys of its column by document, when every document has exactly one.
    by_doc: Vec<Option<&'a [i64]>>,
    entries: usize,
}

impl<'a> Checked<'a> {
    /// A range or values at a path whose entries are, per column, those of ranges of keys, which
    /// a document holds when one of its keys is in one.
    pub fn new(columns: &'a Columns, path: &'a str, predicate: &'a Predicate) -> Option<Self> {
        let mut keys = Vec::new();
        for column in columns.of(path) {
            match predicate {
                Predicate::Range(lower, upper) => match numbers_between(column, predicate) {
                    Some(range) => keys.push((column, range)),
                    None => keys.extend(column.keys_of(column.between(lower, upper))?.map(|range| (column, range))),
                },
                Predicate::In(values) => {
                    for value in values {
                        keys.extend(column.keys_of(column.equal(value))?.map(|range| (column, range)));
                    }
                }
                Predicate::Near(..) | Predicate::Within(_) | Predicate::Relates(..) => return None,
            }
        }
        let entries = keys.iter().map(|(column, keys)| column.with_keys(keys).len()).sum();
        let by_doc = keys.iter().map(|(column, _)| column.keys_by_doc()).collect();
        Some(Self { columns, path, predicate, keys, by_doc, entries })
    }

    /// The values that hold, which is what Lucene's points and terms estimate.
    pub fn cost(&self) -> usize {
        self.entries
    }

    pub fn holds(&self, doc: DocId) -> bool {
        self.keys.iter().zip(&self.by_doc).any(|((column, keys), by_doc)| match by_doc {
            // A document is its own entry: one read instead of finding the entry first.
            Some(by_doc) => by_doc.get(at(doc)).is_some_and(|key| keys.contains(key)),
            None => column.entries(doc).any(|entry| column.keys.get(entry).is_some_and(|key| keys.contains(key))),
        })
    }

    /// Every document that holds, as the index side finds them.
    pub fn select(&self, boost: f32, docs: usize) -> Selected<'a> {
        self.columns.select(self.path, self.predicate, boost, docs)
    }
}

impl Column {
    /// The keys by document, when every document has exactly one: the documents of a unique
    /// column are ascending, so the last one at its own place means every one is.
    pub(super) fn keys_by_doc(&self) -> Option<&[i64]> {
        let dense = self.unique && self.docs.last().and_then(|last| usize::try_from(*last).ok()) == self.docs.len().checked_sub(1);
        dense.then_some(self.keys.as_slice())
    }

    /// Adds the documents of the entries with a key in `keys`, the same ones [`Column::with_keys`]
    /// gives, reading the column in document order.
    pub(super) fn insert_with_keys(&self, keys: &RangeInclusive<i64>, found: &mut [u64]) {
        let mut flush = |(index, bits): (usize, u64)| found.get_mut(index).into_iter().for_each(|word| *word |= bits);
        // The word of the current documents stays in a register: an or into memory per entry
        // waits for the one before it.
        let mut word = (usize::MAX, 0);
        let (docs, values) = (self.docs.chunks(64), self.keys.chunks(64));
        for (docs, values) in docs.zip(values) {
            // 64 entries that are the 64 documents of a word: their bits without a branch.
            if let (Some(first), Some(last), Ok(values)) = (docs.first(), docs.last(), <&[i64; 64]>::try_from(values))
                && at(*first).is_multiple_of(64)
                && at(*last) == at(*first) + 63
            {
                flush((at(*first) / 64, inside(values, keys)));
                continue;
            }
            for (doc, key) in docs.iter().zip(values) {
                let (index, slot) = (at(*doc) / 64, at(*doc) % 64);
                if index != word.0 {
                    flush(std::mem::replace(&mut word, (index, 0)));
                }
                word.1 |= u64::from(keys.contains(key)) << slot;
            }
        }
        flush(word);
    }
}

/// One bit per key that `keys` holds. The comparisons fill a byte each, and a multiplication moves
/// the low bits of 8 bytes into one byte. AVX2 compares four keys in one instruction; without it a
/// 64-bit compare of vectors takes several.
#[multiversion::multiversion(targets("x86_64+avx2", "x86_64+sse4.2"))]
fn inside(values: &[i64; 64], keys: &RangeInclusive<i64>) -> u64 {
    const GATHER: u64 = 0x0102_0408_1020_4080;
    let (lower, upper) = (*keys.start(), *keys.end());
    let mut flags = [0_u8; 64];
    for (flag, key) in flags.iter_mut().zip(values) {
        *flag = u8::from((lower <= *key) & (*key <= upper));
    }
    let eights = flags.chunks_exact(8).filter_map(|eight| <[u8; 8]>::try_from(eight).ok());
    eights.rev().fold(0, |bits, eight| (bits << 8) | (u64::from_le_bytes(eight).wrapping_mul(GATHER) >> 56))
}

/// Above this share of the entries a numeric range reads the whole column: on 1M entries an entry
/// cost about 2.5 ns looked up in value order and 1 ns read in document order.
pub(super) const DENSE: (usize, usize) = (2, 5);

/// The keys of a numeric range on a numeric column.
pub(super) fn numbers_between(column: &Column, predicate: &Predicate) -> Option<RangeInclusive<i64>> {
    match predicate {
        Predicate::Range(lower, upper) if matches!(column.layout, Layout::Long | Layout::Double) => {
            numbers::keys(column.layout, lower, upper)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Bound;

    use super::*;
    use crate::engine::DocId;
    use crate::engine::typed::{Arity, Value};
    use crate::engine::window::{bit_set, insert};

    /// The bits of 64 keys, compared with vector instructions, are those of one compare per key.
    #[rstest::rstest]
    #[case::everything(i64::MIN, i64::MAX)]
    #[case::nothing(1, 0)]
    #[case::one_key(-1, -1)]
    #[case::the_extremes_only(i64::MAX, i64::MAX)]
    #[case::around_zero(-20, 20)]
    fn the_bits_of_keys_are_those_of_each_compare(#[case] lower: i64, #[case] upper: i64) {
        let values: [i64; 64] = std::array::from_fn(|at| match at {
            0 => i64::MIN,
            63 => i64::MAX,
            _ => (i64::try_from(at).unwrap() - 32) * if at % 3 == 0 { -1 } else { 1 },
        });
        let expected = (0..64).filter(|at| (lower..=upper).contains(&values[*at])).fold(0_u64, |bits, at| bits | 1 << at);
        assert_eq!(inside(&values, &(lower..=upper)), expected);
    }

    /// A range that holds most of a column reads it in document order, and finds what a range
    /// that holds few finds.
    #[rstest::rstest]
    #[case::most_of_the_longs(vec![Value::Long(1), Value::Long(5), Value::NanInteger, Value::Long(-2)], 2, Value::Long(-5), Value::Long(5))]
    #[case::a_nan_integer_is_zero(vec![Value::NanInteger, Value::Long(3)], 2, Value::Long(0), Value::Long(0))]
    #[case::doubles_over_words(vec![Value::Double(-0.0), Value::Double(0.5), Value::Double(f64::NAN), Value::Double(2.0)], 50, Value::Double(0.0), Value::Double(2.0))]
    #[case::whole_words((0..300).map(|n| Value::Long(n % 7)).collect(), 1, Value::Long(2), Value::Long(4))]
    fn a_dense_range_finds_what_a_sparse_one_finds(
        #[case] values: Vec<Value>,
        #[case] step: DocId,
        #[case] lower: Value,
        #[case] upper: Value,
    ) {
        // One value per document with a step of 1, else two values every `step` documents.
        let per = if step == 1 { 1 } else { 2 };
        let entries = (0..).zip(values).map(|(entry, value): (DocId, _)| (entry / per * step, Arity::Multiple, value)).collect();
        let column = Column::new(entries);
        let keys = numbers::keys(column.layout, &Bound::Included(lower), &Bound::Included(upper)).unwrap();
        let (mut dense, mut sparse) = (bit_set(320), bit_set(320));
        column.insert_with_keys(&keys, &mut dense);
        column.with_keys(&keys).iter().for_each(|entry| insert(&mut sparse, at(column.docs[at(*entry)])));
        assert_eq!(dense, sparse);
    }

    /// Only a column with one value for every document reads its keys by document, and there the
    /// key of a document is that of its entry.
    #[rstest::rstest]
    #[case::one_each(vec![0, 1, 2, 3], true)]
    #[case::a_document_without(vec![0, 1, 3], false)]
    #[case::the_first_without(vec![1, 2, 3], false)]
    #[case::one_with_two(vec![0, 1, 1, 2], false)]
    fn the_keys_by_document_are_those_of_the_entries(#[case] docs: Vec<DocId>, #[case] by_doc: bool) {
        let entries = docs.iter().zip([7, -3, 12, 5]).map(|(doc, value)| (*doc, Arity::Single, Value::Long(value))).collect();
        let column = Column::new(entries);
        assert_eq!(column.keys_by_doc().is_some(), by_doc);
        for (doc, key) in (0..).zip(column.keys_by_doc().unwrap_or_default()) {
            let entries = column.entries(doc);
            assert_eq!((entries.len(), column.keys.get(entries.start)), (1, Some(key)), "document {doc}");
        }
    }
}
