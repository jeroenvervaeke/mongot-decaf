//! Which numbers of an index a range or a number of a query selects. The bounds become the first and the
//! last key that is in (`InclusiveRangeFactory`, `RangeBoundToLongTransformer`, `LuceneDoubleConversionUtils`).

use std::cmp::Ordering;
use std::ops::{Bound, RangeInclusive};

use super::Value;
use super::columns::Layout;

/// The keys of a column between two bounds. Without a bound a range ends at the largest number that is
/// not infinite, and a bound beyond the largest number leaves nothing.
pub fn keys(layout: Layout, lower: &Bound<Value>, upper: &Bound<Value>) -> Option<RangeInclusive<i64>> {
    let from = limit(layout, lower, Side::Lower)?;
    let to = limit(layout, upper, Side::Upper)?;
    match layout {
        Layout::Double if order(from.1, to.1).is_gt() => None,
        Layout::Double => Some(first_key(from.1)..=last_key(to.1)),
        _ => Some(from.0..=to.0),
    }
}

/// The keys of a number, as the column has it.
pub fn keys_of(layout: Layout, number: &Value) -> Option<RangeInclusive<i64>> {
    let (long, double) = number.number()?;
    Some(if layout == Layout::Double { first_key(double)..=last_key(double) } else { long..=long })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Lower,
    Upper,
}

/// The last number that is in, as an integer and as a double, of which the layout needs one.
#[expect(clippy::cast_possible_truncation, clippy::cast_precision_loss, clippy::as_conversions, reason = "Java's casts")]
fn limit(layout: Layout, bound: &Bound<Value>, side: Side) -> Option<(i64, f64)> {
    let is_lower = side == Side::Lower;
    let ends = if is_lower { (i64::MIN, f64::MIN) } else { (i64::MAX, f64::MAX) };
    let (value, exclusive) = match bound {
        Bound::Unbounded => return Some(ends),
        Bound::Included(value) => (value, false),
        Bound::Excluded(value) => (value, true),
    };
    let (long, double) = value.number()?;
    // How the bound compares with the number at the far end, where nothing is left.
    let far = if is_lower { (i64::MAX, f64::MAX) } else { (i64::MIN, f64::MIN) };
    let compared = match (value, layout) {
        (Value::Long(_), Layout::Double) => double.partial_cmp(&far.1),
        (Value::Long(_), _) => Some(long.cmp(&far.0)),
        (_, Layout::Double) => Some(order(double, far.1)),
        _ => double.partial_cmp(&(far.0 as f64)),
    };
    let beyond = if is_lower { Ordering::Greater } else { Ordering::Less };
    // To Java a NaN is equal to every integer.
    let compared = compared.unwrap_or(Ordering::Equal);
    if compared == beyond || (exclusive && compared.is_eq()) {
        return None;
    }
    let next = |double: f64| match (exclusive, is_lower) {
        (false, _) => double,
        (true, true) => double.next_up(),
        (true, false) => double.next_down(),
    };
    let inside = match (value, exclusive, is_lower) {
        (Value::Long(_), false, _) => long,
        (Value::Long(_), true, true) => long.saturating_add(1),
        (Value::Long(_), true, false) => long.saturating_sub(1),
        (_, _, true) => next(double).ceil() as i64,
        (_, _, false) => next(double).floor() as i64,
    };
    Some((inside, next(double)))
}

/// `Double.compare`, in which a NaN is larger than every number.
fn order(a: f64, b: f64) -> Ordering {
    a.is_nan().cmp(&b.is_nan()).then_with(|| if a.is_nan() { Ordering::Equal } else { a.total_cmp(&b) })
}

/// A column tells -0.0 from 0.0, and a query does not.
fn first_key(double: f64) -> i64 {
    Value::Double(if double == 0.0 { -0.0 } else { double }).key()
}

fn last_key(double: f64) -> i64 {
    Value::Double(if double == 0.0 { 0.0 } else { double }).key()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAN: f64 = f64::NAN;
    const INFINITY: f64 = f64::INFINITY;
    const NUMBERS: [f64; 7] = [f64::NEG_INFINITY, -1.5, -0.0, 0.0, 2.0, INFINITY, NAN];

    fn selected(layout: Layout, lower: Bound<f64>, upper: Bound<f64>) -> Vec<f64> {
        let bounds = keys(layout, &lower.map(Value::Double), &upper.map(Value::Double));
        let key =
            |number: f64| if layout == Layout::Double { Value::Double(number).key() } else { Value::Double(number).number().unwrap().0 };
        NUMBERS.into_iter().filter(|number| bounds.as_ref().is_some_and(|keys| keys.contains(&key(*number)))).collect()
    }

    /// What the real classes find.
    #[rstest::rstest]
    #[case::an_open_range_has_no_infinity(Bound::Included(0.0), Bound::Unbounded, "[-0.0, 0.0, 2.0]")]
    #[case::unless_it_is_below(Bound::Unbounded, Bound::Excluded(INFINITY), "[-1.5, -0.0, 0.0, 2.0]")]
    #[case::nothing_is_above_infinity(Bound::Included(INFINITY), Bound::Unbounded, "[]")]
    #[case::nor_equal_to_it(Bound::Included(INFINITY), Bound::Included(INFINITY), "[]")]
    #[case::nan_is_above_everything(Bound::Unbounded, Bound::Included(NAN), "[-1.5, -0.0, 0.0, 2.0, inf, NaN]")]
    #[case::and_not_equal_to_itself(Bound::Included(NAN), Bound::Included(NAN), "[]")]
    #[case::both_zeros_are_excluded(Bound::Excluded(-0.0), Bound::Unbounded, "[2.0]")]
    fn doubles(#[case] lower: Bound<f64>, #[case] upper: Bound<f64>, #[case] expected: &str) {
        assert_eq!(format!("{:?}", selected(Layout::Double, lower, upper)), expected);
    }

    #[rstest::rstest]
    #[case::infinity_is_the_largest_integer(Bound::Included(0.5), Bound::Unbounded, "[2.0, inf]")]
    #[case::nan_is_zero(Bound::Included(NAN), Bound::Included(NAN), "[-0.0, 0.0, NaN]")]
    fn integers(#[case] lower: Bound<f64>, #[case] upper: Bound<f64>, #[case] expected: &str) {
        assert_eq!(format!("{:?}", selected(Layout::Long, lower, upper)), expected);
    }
}
