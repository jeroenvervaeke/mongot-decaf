//! Numbers that order the values of a column as [`super::super::mql_order`] does, to sort many
//! documents without a [`Value`] each.

use super::{Column, Layout, PartReader, Reader, Value, sortable};
use crate::engine::DocId;

/// The documents of a segment with their keys, in the order of their values.
pub type Walk<'a> = Box<dyn Iterator<Item = (DocId, u64)> + 'a>;

impl<'a> Reader<'a> {
    /// Whether [`Reader::order_keys`] orders every value: the numbers are all longs or all
    /// doubles, and no integer came in as a NaN, next to nulls only. A long and a double can be
    /// too close for one number to order them both.
    pub fn orders_by_keys(&self) -> bool {
        let columns = self.parts.iter().flat_map(|part| part.columns);
        let mut numbers = columns.clone().filter(|column| !is_nulls(column));
        let layout = numbers.clone().next().map(|column| column.layout);
        numbers
            .all(|column| Some(column.layout) == layout && column.nans.is_empty() && matches!(column.layout, Layout::Long | Layout::Double))
    }

    /// Per value of a document a number in the order of its value, or `None` for a null, when
    /// [`Reader::orders_by_keys`]. A NaN is the lowest number.
    pub fn order_keys(&self, doc: DocId) -> impl Iterator<Item = Option<u64>> + use<'a> {
        let (doc, columns) = self.part(doc).map_or((0, &[][..]), |part| (doc - part.base, part.columns));
        columns.iter().flat_map(move |column| {
            let keys = column.keys.get(column.entries(doc)).unwrap_or_default();
            keys.iter().map(move |key| match column.layout {
                Layout::Double if f64::from_bits(sortable(*key).cast_unsigned()).is_nan() => Some(0),
                Layout::Long | Layout::Double => Some(order_key(*key)),
                _ => None,
            })
        })
    }

    /// Per segment, its documents that have a value with their [`Reader::order_keys`], in the
    /// order of the values, lowest first unless `descending`. Only when [`Reader::orders_by_keys`],
    /// no document has two values or a null, and no value is a NaN, which a column keeps apart.
    pub fn in_order(&self, descending: bool) -> Option<Vec<Walk<'a>>> {
        let plain = |column: &Column| {
            let is_nan = |entry: Option<&u32>| {
                let key = entry.and_then(|entry| column.keys.get(usize::try_from(*entry).ok()?));
                column.layout == Layout::Double && key.is_some_and(|key| f64::from_bits(sortable(*key).cast_unsigned()).is_nan())
            };
            column.unique && !is_nulls(column) && !is_nan(column.order.first()) && !is_nan(column.order.last())
        };
        let columns = || self.parts.iter().flat_map(|part| part.columns);
        if !self.orders_by_keys() || !columns().all(plain) {
            return None;
        }
        let mut walks: Vec<Walk<'a>> = Vec::new();
        for &PartReader { base, columns, .. } in &self.parts {
            for column in columns {
                let entry = move |entry: &u32| {
                    let entry = usize::try_from(*entry).ok()?;
                    Some((base + column.docs.get(entry)?, order_key(*column.keys.get(entry)?)))
                };
                walks.push(if descending {
                    Box::new(column.order.iter().rev().filter_map(entry))
                } else {
                    Box::new(column.order.iter().filter_map(entry))
                });
            }
        }
        Some(walks)
    }
}

/// The keys of a segment in which every document has one number, at the place of the document,
/// so that [`Reader::order_keys`] of a document is one read.
pub struct DenseKeys<'a> {
    base: DocId,
    keys: &'a [i64],
    double: bool,
}

impl DenseKeys<'_> {
    /// The first document of the segment.
    pub fn base(&self) -> DocId {
        self.base
    }

    /// [`Reader::order_keys`] of a document of this segment, which has one key; `None` for a
    /// document of another segment.
    pub fn key(&self, doc: DocId) -> Option<u64> {
        let key = *self.keys.get(usize::try_from(doc.checked_sub(self.base)?).ok()?)?;
        Some(if self.double && f64::from_bits(sortable(key).cast_unsigned()).is_nan() { 0 } else { order_key(key) })
    }

    /// Starts loading the key of a document of this segment into the caches, so that
    /// [`DenseKeys::key`] of it soon after waits less. A hint only: it changes no result.
    pub fn prefetch(&self, doc: DocId) {
        let at = usize::try_from(doc.saturating_sub(self.base)).unwrap_or(usize::MAX);
        if let Some(key) = self.keys.get(at) {
            crate::engine::vector::kernels::prefetch(std::slice::from_ref(key));
        }
    }
}

impl<'a> Reader<'a> {
    /// Per segment its [`DenseKeys`], when [`Reader::orders_by_keys`] and in every segment every
    /// document has exactly one value.
    pub fn dense_keys(&self) -> Option<Vec<DenseKeys<'a>>> {
        if !self.orders_by_keys() {
            return None;
        }
        let dense = |part: &PartReader<'a>| match part.columns {
            [column] => column.keys_by_doc().map(|keys| DenseKeys { base: part.base, keys, double: column.layout == Layout::Double }),
            _ => None,
        };
        self.parts.iter().map(dense).collect()
    }
}

/// Whether a column has nulls and nothing else.
fn is_nulls(column: &Column) -> bool {
    column.layout == Layout::Distinct && column.distinct.iter().all(|value| *value == Value::Null)
}

/// The number that orders a double as [`super::super::mql_order`] does, as [`Reader::order_keys`]
/// gives them.
pub fn double_key(value: f64) -> u64 {
    if value.is_nan() { 0 } else { order_key(Value::Double(value).key()) }
}

/// An ordering key, signed, as an unsigned number in the same order.
fn order_key(key: i64) -> u64 {
    key.cast_unsigned() ^ (1 << 63)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::nan_lowest(f64::NAN, f64::NEG_INFINITY)]
    #[case::negative_nan_lowest(-f64::NAN, f64::NEG_INFINITY)]
    #[case::negative_zero_below_zero(-0.0, 0.0)]
    #[case::negative(-2.5, -1.0)]
    #[case::small(f64::MIN_POSITIVE, 1.0)]
    #[case::infinite(f64::MAX, f64::INFINITY)]
    fn a_double_key_orders_as_mql(#[case] low: f64, #[case] high: f64) {
        assert!(double_key(low) < double_key(high));
        assert_eq!(super::super::super::mql_order(&Value::Double(low), &Value::Double(high)), std::cmp::Ordering::Less);
    }
}
