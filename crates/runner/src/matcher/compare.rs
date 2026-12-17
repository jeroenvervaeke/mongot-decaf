use std::cmp::Ordering;

use bson::Bson;

use super::{Matcher, describe};
use crate::template::{BsonType, Comparison, Operator, Template, Tolerance};

/// Compares two values that must have the same BSON type. Types without an order only support
/// `$$eq` and `$$ne`.
pub(super) fn values(c: Comparison, got: &Bson, want: &Bson) -> Result<(), String> {
    if BsonType::of(got) != BsonType::of(want) {
        return Err(format!(
            "cannot compare with {} of a different type",
            describe(want)
        ));
    }
    let holds_for = match (ordering(got, want), c) {
        (Some(o), _) => holds(c, o),
        (None, Comparison::Eq) => got == want,
        (None, Comparison::Ne) => got != want,
        (None, Comparison::Gt | Comparison::Gte | Comparison::Lt | Comparison::Lte) => {
            return Err(format!(
                "values of type {:?} have no order",
                BsonType::of(want)
            ));
        }
    };
    if holds_for {
        Ok(())
    } else {
        Err(format!("expected {c:?} {}", describe(want)))
    }
}

/// Compares a runner-produced number with an expectation of any numeric type.
pub(super) fn number(m: &Matcher<'_>, expected: &Template, actual: i64) -> Result<(), String> {
    let want = |t: &Template| -> Result<f64, String> {
        let value = match t {
            Template::Op(op) => {
                let Operator::Ref(name) = &**op else {
                    return Err(format!("{op:?} cannot compare with a number"));
                };
                m.captures.get(name).map_err(|e| e.to_string())?.clone()
            }
            Template::Scalar(b) => b.clone(),
            Template::Document(_) | Template::Array(_) => {
                return Err("expected a number in the scenario".to_owned());
            }
        };
        as_f64(&value).ok_or_else(|| {
            format!(
                "expected a number in the scenario, found {}",
                describe(&value)
            )
        })
    };
    let got = f64_of(actual);
    let (c, target) = match expected {
        Template::Op(op) => match &**op {
            Operator::Any => return Ok(()),
            Operator::Type(BsonType::Int | BsonType::Long | BsonType::Double) => return Ok(()),
            Operator::Compare(c, t) => (*c, want(t)?),
            Operator::AllOf(ops) => {
                return ops
                    .iter()
                    .try_for_each(|op| number(m, &Template::Op(Box::new(op.clone())), actual));
            }
            Operator::Ref(_) => (Comparison::Eq, want(expected)?),
            Operator::OneOf(items) => {
                return if items.iter().any(|t| number(m, t, actual).is_ok()) {
                    Ok(())
                } else {
                    Err(format!("expected one of {items:?}"))
                };
            }
            other @ (Operator::Absent
            | Operator::Type(_)
            | Operator::Contains(_)
            | Operator::Regex(_)
            | Operator::Len(_)
            | Operator::Unordered(_)
            | Operator::Partial(_)
            | Operator::Rest
            | Operator::Golden(_)
            | Operator::Repeat { .. }
            | Operator::Fill { .. }) => return Err(format!("{other:?} cannot match a number")),
        },
        Template::Scalar(_) | Template::Document(_) | Template::Array(_) => {
            (Comparison::Eq, want(expected)?)
        }
    };
    let ordering = got.partial_cmp(&target).ok_or("not comparable")?;
    if holds(c, ordering) {
        Ok(())
    } else {
        Err(format!("expected {c:?} {target}"))
    }
}

/// Equality of a golden value, with an optional tolerance in units in the last place.
/// Equal type and value, where a NaN double equals a NaN double: NaN is a value mongot returns.
pub(super) fn same_scalar(want: &Bson, got: &Bson) -> bool {
    match (want, got) {
        (Bson::Double(a), Bson::Double(b)) if a.is_nan() && b.is_nan() => true,
        (want, got) => want == got,
    }
}

pub(super) fn golden_equal(want: &Bson, got: &Bson, tolerance: Option<Tolerance>) -> bool {
    match (want, got, tolerance) {
        (Bson::Double(a), Bson::Double(b), Some(Tolerance { ulps })) => {
            ulp_distance(*a, *b) <= ulps
        }
        _ => want == got,
    }
}

fn holds(c: Comparison, ordering: Ordering) -> bool {
    match c {
        Comparison::Eq => ordering == Ordering::Equal,
        Comparison::Ne => ordering != Ordering::Equal,
        Comparison::Gt => ordering == Ordering::Greater,
        Comparison::Gte => ordering != Ordering::Less,
        Comparison::Lt => ordering == Ordering::Less,
        Comparison::Lte => ordering != Ordering::Greater,
    }
}

fn ordering(got: &Bson, want: &Bson) -> Option<Ordering> {
    match (got, want) {
        (Bson::Int32(a), Bson::Int32(b)) => Some(a.cmp(b)),
        (Bson::Int64(a), Bson::Int64(b)) => Some(a.cmp(b)),
        (Bson::Double(a), Bson::Double(b)) => a.partial_cmp(b),
        (Bson::String(a), Bson::String(b)) => Some(a.cmp(b)),
        (Bson::DateTime(a), Bson::DateTime(b)) => Some(a.cmp(b)),
        (Bson::Timestamp(a), Bson::Timestamp(b)) => {
            Some((a.time, a.increment).cmp(&(b.time, b.increment)))
        }
        _ => None,
    }
}

fn as_f64(value: &Bson) -> Option<f64> {
    value
        .as_i32()
        .map(f64::from)
        .or_else(|| value.as_i64().map(f64_of))
        .or_else(|| value.as_f64())
}

#[expect(
    clippy::as_conversions,
    reason = "counts and statuses are far below 2^53, so the conversion is exact"
)]
fn f64_of(i: i64) -> f64 {
    i as f64
}

fn ulp_distance(a: f64, b: f64) -> u64 {
    let key = |x: f64| {
        let bits = x.to_bits();
        if bits >> 63 == 1 {
            !bits
        } else {
            bits | (1 << 63)
        }
    };
    key(a).abs_diff(key(b))
}
