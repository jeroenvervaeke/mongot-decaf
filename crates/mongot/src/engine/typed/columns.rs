//! The typed values of a segment: one column per path and type, with the entries ordered by
//! value next to it, so that a range is a slice.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ops::{Bound, Range, RangeInclusive};

use bson::Bson;
use serde::{Deserialize, Serialize};

mod keys;
mod tally;

pub use keys::double_key;

use super::dense::{DENSE, numbers_between};
use super::near::Nearest;
use super::{Arity, Predicate, Value, nearness, numbers, within};
use crate::engine::mappings::{Definition, FieldType};
use crate::engine::window::{at, bit_set, insert, narrow, slots};
use crate::engine::{DocId, Engine, Matches};

/// The values of every path that documents being indexed have, in document order.
#[derive(Debug, Default)]
pub struct Draft(pub(super) HashMap<String, Vec<Entry>>);

/// A value of a document.
pub(super) type Entry = (DocId, Arity, Value);

impl Draft {
    /// Notes that the document has the path, if the definition covers it (`markFieldNameExists`).
    pub fn add_present(&mut self, definition: &Definition, doc: DocId, path: &str, arity: Arity) {
        if !definition.types(path).is_empty() {
            self.entries(path).push((doc, arity, Value::Present));
        }
    }

    /// Adds what the definition indexes of a value that is not an array: a typed value, or the
    /// geometry a document is.
    pub fn add_value(&mut self, definition: &Definition, doc: DocId, path: &str, value: &Bson, arity: Arity) {
        let types = definition.types(path);
        if let Bson::Document(geometry) = value {
            let geo = types.iter().find_map(|kind| if let FieldType::Geo(geo) = kind { Some(geo) } else { None });
            geo.into_iter().for_each(|geo| self.add_geometry(geo, doc, path, geometry, arity));
        } else if let Some(value) = Value::of(value) {
            let column = |kind: &FieldType, value: &Value| if *value == Value::Null { path.to_owned() } else { kind.column(path) };
            let indexed = |kind| value.clone().indexed(kind, path, arity).map(|value| (column(kind, &value), value));
            let mut indexed: Vec<_> = types.iter().filter_map(indexed).collect();
            // Every type of a path accepts a null, which is kept once, as `$type:null` of the path.
            indexed.dedup();
            indexed.into_iter().for_each(|(column, value)| self.entries(&column).push((doc, arity, value)));
        }
    }

    /// Adds the values in columns, for the documents that `keep` maps to a new number.
    pub fn copy(&mut self, columns: &Columns, keep: impl Fn(DocId) -> Option<DocId>) {
        for (path, values) in &columns.0 {
            let entries = self.entries(path);
            let present = slots(&values.present).map(|slot| slot + values.from * 64);
            let present = present.filter_map(|doc| Some((keep(narrow(doc))?, Arity::Single, Value::Present)));
            entries.extend(present);
            for column in &values.columns {
                let docs = column.docs.iter().zip(&column.arities).enumerate();
                entries.extend(docs.filter_map(|(entry, (doc, arity))| Some((keep(*doc)?, *arity, column.original(entry)?.into_owned()))));
            }
        }
    }

    fn entries(&mut self, path: &str) -> &mut Vec<Entry> {
        self.0.entry(path.to_owned()).or_default()
    }

    /// The columns of a segment of `docs` documents.
    /// The entries of a document follow each other, but the documents may be in any order.
    pub fn columns(self, docs: usize) -> Columns {
        let values = |(path, mut entries): (String, Vec<Entry>)| {
            entries.sort_by_key(|entry| entry.0);
            (path, Values::new(entries, docs))
        };
        Columns(self.0.into_iter().map(values).collect())
    }
}

/// The values of every path in a segment.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Columns(#[serde(serialize_with = "crate::engine::saved::sorted")] HashMap<String, Values>);

#[derive(Debug, Serialize, Deserialize)]
struct Values {
    /// The documents that have the path, as a bit set from its word `from` on. A path of one
    /// document among many embedded ones costs a word, not a bit for every document.
    from: usize,
    present: Vec<u64>,
    columns: Vec<Column>,
}

/// The values of one type at a path, in document order.
#[derive(Debug, Serialize, Deserialize)]
pub struct Column {
    pub(super) layout: Layout,
    pub(super) docs: Vec<DocId>,
    pub(super) arities: Vec<Arity>,
    /// Per value a number that orders the values: the value itself, or its place in `distinct`.
    pub(super) keys: Vec<i64>,
    distinct: Vec<Value>,
    /// The entries ordered by value, for the types that have an order.
    order: Vec<u32>,
    /// The entries of integers that came in as a NaN.
    nans: Vec<u32>,
    /// No document has two values.
    pub(super) unique: bool,
    /// No value is in an array.
    pub(super) single: bool,
    #[serde(skip)]
    narrow: std::sync::OnceLock<Option<Vec<u16>>>,
}

/// How the keys of a column stand for its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Layout {
    Long,
    Date,
    Double,
    /// The sorted distinct values are kept next to the keys.
    Distinct,
    /// Points and shapes have no order; `distinct` has the value of every entry.
    Geo,
}

/// The documents a predicate selects.
pub enum Selected<'a> {
    /// As a bit set, with their number if that is known. They all score the same.
    Same(Vec<u64>, Option<usize>),
    /// Each with its own score.
    Scored(Matches),
    Near(Nearest<'a>),
}

impl Values {
    fn new(entries: Vec<Entry>, docs: usize) -> Self {
        let words = entries.iter().filter(|entry| entry.2 == Value::Present && at(entry.0) < docs).map(|entry| at(entry.0) / 64);
        let (from, to) = words.fold((usize::MAX, 0), |(from, to), word| (from.min(word), to.max(word + 1)));
        let from = from.min(to);
        let mut present = bit_set((to - from) * 64);
        let mut groups: Vec<(std::mem::Discriminant<Value>, Vec<Entry>)> = Vec::new();
        for entry in entries {
            let like = if entry.2 == Value::NanInteger { &Value::Long(0) } else { &entry.2 };
            let kind = std::mem::discriminant(like);
            if entry.2 == Value::Present {
                at(entry.0).checked_sub(from * 64).into_iter().for_each(|slot| insert(&mut present, slot));
            } else if let Some((_, group)) = groups.iter_mut().find(|(other, _)| *other == kind) {
                group.push(entry);
            } else {
                groups.push((kind, vec![entry]));
            }
        }
        Self { from, present, columns: groups.into_iter().map(|(_, group)| Column::new(group)).collect() }
    }
}

impl Column {
    /// A column of entries with values of one type.
    pub(super) fn new(entries: Vec<Entry>) -> Self {
        let layout = match entries.first() {
            Some((.., Value::Long(_) | Value::NanInteger)) => Layout::Long,
            Some((.., Value::Date(_))) => Layout::Date,
            Some((.., Value::Double(_))) => Layout::Double,
            Some((.., Value::Point(..) | Value::Shape(_))) => Layout::Geo,
            _ => Layout::Distinct,
        };
        let docs: Vec<DocId> = entries.iter().map(|entry| entry.0).collect();
        let arities: Vec<Arity> = entries.iter().map(|entry| entry.1).collect();
        let single = arities.iter().all(|arity| *arity == Arity::Single);
        let values: Vec<Value> = entries.into_iter().map(|entry| entry.2).collect();
        let unique = docs.is_sorted_by(|a, b| a < b);
        let nans = (0..).zip(&values).filter(|(_, value)| **value == Value::NanInteger).map(|(entry, _)| entry).collect();
        let mut column = Self {
            layout,
            docs,
            arities,
            keys: Vec::new(),
            distinct: Vec::new(),
            order: Vec::new(),
            nans,
            unique,
            single,
            narrow: std::sync::OnceLock::new(),
        };
        match layout {
            Layout::Geo => column.distinct = values,
            Layout::Distinct => {
                let by_value = |a: &Value, b: &Value| a.compare(b).unwrap_or(Ordering::Equal);
                let mut distinct: Vec<&Value> = values.iter().collect();
                distinct.sort_unstable_by(|a, b| by_value(a, b));
                distinct.dedup();
                let place = |value: &Value| distinct.partition_point(|other| by_value(other, value).is_lt());
                column.keys = values.iter().map(|value| i64::try_from(place(value)).unwrap_or(i64::MAX)).collect();
                column.distinct = distinct.into_iter().cloned().collect();
            }
            Layout::Long | Layout::Date | Layout::Double => column.keys = values.iter().map(Value::key).collect(),
        }
        column.order = (0..narrow(column.keys.len())).collect();
        column.order.sort_unstable_by_key(|entry| (column.keys.get(at(*entry)), *entry));
        column
    }

    /// The value of an entry.
    pub(super) fn value(&self, entry: usize) -> Option<Cow<'_, Value>> {
        let key = self.keys.get(entry).copied();
        match self.layout {
            Layout::Long => key.map(|key| Cow::Owned(Value::Long(key))),
            Layout::Date => key.map(|key| Cow::Owned(Value::Date(key))),
            Layout::Double => key.map(|key| Cow::Owned(Value::Double(f64::from_bits(sortable(key).cast_unsigned())))),
            Layout::Distinct => self.distinct.get(usize::try_from(key?).ok()?).map(Cow::Borrowed),
            Layout::Geo => self.distinct.get(entry).map(Cow::Borrowed),
        }
    }

    /// The value of an entry as it was indexed.
    fn original(&self, entry: usize) -> Option<Cow<'_, Value>> {
        let is_nan = !self.nans.is_empty() && self.nans.binary_search(&narrow(entry)).is_ok();
        if is_nan { Some(Cow::Owned(Value::NanInteger)) } else { self.value(entry) }
    }

    /// The value of an entry that sorts and facets see.
    fn sorted(&self, entry: usize) -> Option<Cow<'_, Value>> {
        let original = self.original(entry)?;
        Some(if *original == Value::NanInteger { Cow::Owned(Value::NanInteger.for_sorting()) } else { original })
    }

    /// The entries whose values lie between two bounds.
    pub(super) fn between(&self, lower: &Bound<Value>, upper: &Bound<Value>) -> &[u32] {
        if matches!(self.layout, Layout::Long | Layout::Double) {
            return numbers::keys(self.layout, lower, upper).map_or(&[], |keys| self.with_keys(&keys));
        }
        let inside = |entry: &u32, bound, side| self.value(at(*entry)).is_some_and(|value| within(&value, bound, side));
        let from = self.order.partition_point(|entry| !inside(entry, lower, Ordering::Greater));
        let rest = self.order.get(from..).unwrap_or_default();
        rest.get(..rest.partition_point(|entry| inside(entry, upper, Ordering::Less))).unwrap_or_default()
    }

    /// The entries with a value (`InQueryFactory`).
    pub(super) fn equal(&self, query: &Value) -> &[u32] {
        match self.layout {
            Layout::Long | Layout::Double => numbers::keys_of(self.layout, query).map_or(&[], |keys| self.with_keys(&keys)),
            _ => self.between(&Bound::Included(query.clone()), &Bound::Included(query.clone())),
        }
    }

    /// The keys of some entries: `Some(None)` when there are none, and `None` when they are not
    /// exactly the entries of a range of keys, so that a check of a document's keys finds what
    /// [`Columns::select`] finds.
    pub(super) fn keys_of(&self, entries: &[u32]) -> Option<Option<RangeInclusive<i64>>> {
        let (Some(first), Some(last)) = (entries.first(), entries.last()) else {
            return Some(None);
        };
        let (first, last) = (*self.keys.get(at(*first))?, *self.keys.get(at(*last))?);
        let keys = first.min(last)..=first.max(last);
        (self.with_keys(&keys) == entries).then_some(Some(keys))
    }

    pub(super) fn with_keys(&self, keys: &RangeInclusive<i64>) -> &[u32] {
        let key = |entry: &u32| self.keys.get(at(*entry));
        let from = self.order.partition_point(|entry| key(entry) < Some(keys.start()));
        let to = self.order.partition_point(|entry| key(entry) <= Some(keys.end()));
        self.order.get(from..to).unwrap_or_default()
    }
}

impl Value {
    /// A number that orders the values of one numeric type.
    pub fn key(&self) -> i64 {
        match self {
            Self::Long(value) | Self::Date(value) => *value,
            Self::Double(value) => sortable(value.to_bits().cast_signed()),
            _ => 0,
        }
    }
}

/// `NumericUtils.sortableDoubleBits`: the bits of a double as a number that orders as the double
/// does, and back.
fn sortable(bits: i64) -> i64 {
    bits ^ ((bits >> 63) & i64::MAX)
}

impl Columns {
    /// The documents that have `path`, as a bit set of a segment of `docs` documents.
    /// The paths that some document of the segment has.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    pub fn present(&self, path: &str, docs: usize) -> Option<Vec<u64>> {
        let values = self.0.get(path)?;
        let mut present = bit_set(values.from * 64);
        present.extend(&values.present);
        present.resize(docs.div_ceil(64), 0);
        Some(present)
    }

    /// The documents with a value at `path` that satisfies the predicate, in a segment of `docs`
    /// documents. A document scores as the best of its values.
    pub fn select(&self, path: &str, predicate: &Predicate, boost: f32, docs: usize) -> Selected<'_> {
        let (mut found, mut entries, mut unique) = (bit_set(docs), 0, true);
        let mut add = |column: &Column, selected: &[u32]| {
            // Most entries in: reading the column in document order is faster than looking each
            // entry up in value order, which misses the cache once per entry.
            match numbers_between(column, predicate) {
                Some(keys) if selected.len() * DENSE.1 > column.docs.len() * DENSE.0 => column.insert_with_keys(&keys, &mut found),
                // Every document has one entry, its own number: no need to look its document up.
                _ if column.keys_by_doc().is_some() => selected.iter().for_each(|entry| insert(&mut found, at(*entry))),
                _ => selected.iter().filter_map(|entry| column.docs.get(at(*entry))).for_each(|doc| insert(&mut found, at(*doc))),
            }
            unique &= selected.is_empty() || (entries == 0 && column.unique);
            entries += selected.len();
        };
        for column in self.of(path) {
            match predicate {
                // The shapes of a field are in another column than its points, and have no distance.
                Predicate::Near(origin, pivot) if column.layout == Layout::Geo => {
                    if matches!(column.distinct.first(), Some(Value::Point(..))) {
                        return Selected::Scored(column.nearest(origin, *pivot, boost));
                    }
                }
                Predicate::Near(origin, pivot) => {
                    if let Some(near) = Nearest::new(column, origin, *pivot, boost) {
                        return Selected::Near(near);
                    }
                }
                Predicate::Range(lower, upper) => add(column, column.between(lower, upper)),
                Predicate::In(queries) => {
                    for query in queries {
                        add(column, column.equal(query));
                    }
                }
                Predicate::Within(_) | Predicate::Relates(..) => {
                    let holds = |(entry, value): (u32, &Value)| predicate.holds(value).then_some(entry);
                    add(column, &(0..).zip(&column.distinct).filter_map(holds).collect::<Vec<u32>>());
                }
            }
        }
        Selected::Same(found, unique.then_some(entries))
    }

    /// The paths with values that Lucene has as terms, with a value of each type of them.
    pub fn term_paths(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.0.iter().flat_map(|(path, values)| {
            let distinct = values.columns.iter().filter(|column| column.layout == Layout::Distinct);
            distinct.filter_map(|column| column.distinct.first()).map(move |value| (path.as_str(), value))
        })
    }

    /// The distinct values of each type at `path`, those of deleted documents included.
    pub fn distinct(&self, path: &str) -> impl Iterator<Item = &[Value]> {
        self.of(path).iter().map(|column| column.distinct.as_slice())
    }

    /// The columns at `path`, one per type of value.
    pub(super) fn of(&self, path: &str) -> &[Column] {
        self.0.get(path).map_or(&[], |values| values.columns.as_slice())
    }

    /// The numbers at `path`.
    pub fn numbers(&self, path: &str) -> Option<&Column> {
        self.of(path).iter().find(|column| matches!(column.layout, Layout::Long | Layout::Double))
    }
}

impl Column {
    /// The single number of a document, as the doc values of a number field give it.
    pub fn number(&self, doc: DocId) -> Option<f64> {
        let entry = self.entries(doc).next().filter(|entry| self.arities.get(*entry) == Some(&Arity::Single))?;
        self.value(entry)?.number().map(|(_, double)| double)
    }

    /// The entries of a document.
    pub(super) fn entries(&self, doc: DocId) -> Range<usize> {
        let is_own = |entry: &usize| self.docs.get(*entry) == Some(&doc);
        // Where every document has one value, a document is its own entry.
        let first = Some(at(doc)).filter(|entry| self.unique && is_own(entry));
        let first = first.unwrap_or_else(|| self.docs.partition_point(|other| *other < doc));
        first..first + (first..).take_while(is_own).take(if self.unique { 1 } else { usize::MAX }).count()
    }

    /// The documents with a point, each with the score of the one nearest to `origin`.
    #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "the double score narrows to float, as in Lucene")]
    fn nearest(&self, origin: &Value, pivot: f64, boost: f32) -> Matches {
        let mut matches = Matches::new();
        for ((doc, arity), value) in self.docs.iter().zip(&self.arities).zip(&self.distinct) {
            let near = nearness(*arity, value, origin, pivot);
            matches.extend(near.map(|near| (*doc, (f64::from(boost) * near) as f32)));
        }
        matches.dedup_by(|next, kept| {
            next.0 == kept.0 && {
                kept.1 = kept.1.max(next.1);
                true
            }
        });
        matches
    }
}

/// One column of the whole index, to look up documents one after the other.
pub struct Reader<'a> {
    parts: Vec<PartReader<'a>>,
}

struct PartReader<'a> {
    base: DocId,
    columns: &'a [Column],
    /// The distinct strings of the parts before this one.
    ordinals: usize,
}

impl<'a> Reader<'a> {
    /// The values of a document, nulls included. Those of one type are in the order in which
    /// they were indexed.
    pub fn values(&self, doc: DocId) -> impl Iterator<Item = Cow<'a, Value>> + use<'a> {
        let (doc, columns) = self.part(doc).map_or((0, &[][..]), |part| (doc - part.base, part.columns));
        columns.iter().flat_map(move |column| column.entries(doc).filter_map(|entry| column.sorted(entry)))
    }

    /// The strings of a document, each as a number below [`Reader::ordinals`]. Equal strings have
    /// the same number within a segment only.
    pub fn strings(&self, doc: DocId) -> impl Iterator<Item = usize> + use<'a> {
        let part = self.part(doc).and_then(|part| Some((part, strings(part.columns)?)));
        let entries = part.map(|(part, column)| (part.ordinals, column, column.entries(doc - part.base)));
        entries.into_iter().flat_map(|(before, column, entries)| {
            let keys = column.keys.get(entries).unwrap_or_default();
            keys.iter().filter_map(move |key| Some(before + usize::try_from(*key).ok()?))
        })
    }

    pub fn ordinals(&self) -> usize {
        self.parts.last().map_or(0, |part| part.ordinals + strings(part.columns).map_or(0, |column| column.distinct.len()))
    }

    pub fn string(&self, ordinal: usize) -> Option<&'a str> {
        let part = self.parts.get(self.parts.partition_point(|part| part.ordinals <= ordinal).checked_sub(1)?)?;
        match strings(part.columns)?.distinct.get(ordinal - part.ordinals)? {
            Value::Token(text) => Some(text),
            _ => None,
        }
    }

    /// Every value with its document, in the order of the documents per segment and type.
    pub fn into_all(self) -> impl Iterator<Item = (DocId, Arity, Cow<'a, Value>)> {
        self.parts.into_iter().flat_map(|part| {
            let of = move |column: &'a Column| {
                let entries = column.docs.iter().zip(&column.arities).enumerate();
                entries.filter_map(move |(entry, (doc, arity))| Some((part.base + doc, *arity, column.value(entry)?)))
            };
            part.columns.iter().flat_map(of)
        })
    }

    /// An estimate of the number of distinct strings as the reference makes it
    /// (`AggregationValidator.tokenFieldCardinalityUpperBound`).
    pub fn cardinality(&self) -> usize {
        let sizes = self.parts.iter().filter_map(|part| Some(strings(part.columns)?.distinct.len()));
        sizes.max().unwrap_or(0).max(self.ordinals() / 2)
    }

    fn part(&self, doc: DocId) -> Option<&PartReader<'a>> {
        self.parts.get(self.parts.partition_point(|part| part.base <= doc).checked_sub(1)?)
    }
}

/// The column with strings, if there is one.
fn strings(columns: &[Column]) -> Option<&Column> {
    columns.iter().find(|column| matches!(column.distinct.first(), Some(Value::Token(_))))
}

impl Engine {
    /// The values in a column, which is a path or what [`super::FieldType::column`] gives.
    pub fn reader(&self, column: &str) -> Reader<'_> {
        let mut ordinals = 0;
        let parts = self.parts.iter().map(|part| {
            let columns = part.segment.typed.of(column);
            let reader = PartReader { base: part.base, columns, ordinals };
            ordinals += strings(columns).map_or(0, |column| column.distinct.len());
            reader
        });
        Reader { parts: parts.collect() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A document with many fields among many embedded documents once kept a bit per document
    /// for each field.
    #[rstest::rstest]
    #[case(&[1000], 2000, 15, 1)]
    #[case(&[3, 1000], 2000, 0, 16)]
    #[case(&[], 2000, 0, 0)]
    fn a_path_keeps_the_words_from_its_first_to_its_last_document(
        #[case] docs: &[DocId],
        #[case] segment: usize,
        #[case] from: usize,
        #[case] words: usize,
    ) {
        let entries = docs.iter().map(|doc| (*doc, Arity::Single, Value::Present)).collect();
        let columns = Draft(HashMap::from([("k".to_owned(), entries)])).columns(segment);
        let values = columns.0.get("k").unwrap();
        assert_eq!((values.from, values.present.len()), (from, words));
        let mut expected = bit_set(segment);
        docs.iter().for_each(|doc| insert(&mut expected, at(*doc)));
        assert_eq!(columns.present("k", segment), Some(expected));
    }
}
