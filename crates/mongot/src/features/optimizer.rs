//! `QueryOptimizer` with its one rule for operators, `RangeBoundsMergeOperatorRule`: a lower and
//! an upper half of a range on one path in the `filter` of a compound become one range. Both of
//! its feature flags are off by default.

use bson::{Bson, Document};

use crate::bsonx::{self, Context};
use crate::engine::Value;
use crate::overrides;
use crate::query::typed_range::Range;

pub const OPTIMIZER: &str = "mongot.featureFlag.queryOptimizer";
pub const MERGE_BOUNDS: &str = "mongot.featureFlag.rangeBoundsMergeOptimization";

/// The operator with its ranges merged, and how many compounds that changed. `None` when the
/// optimizer is off or has nothing to do.
pub fn optimized(operator: &Document) -> Option<(Document, usize)> {
    let enabled = [OPTIMIZER, MERGE_BOUNDS].into_iter().all(|flag| overrides::dynamic_feature_flag(flag).unwrap_or(false));
    let mut operator = operator.clone();
    let fired = if enabled { merge(&mut operator) } else { 0 };
    (fired > 0).then_some((operator, fired))
}

/// Merges the ranges of a compound after those of the compounds inside it.
fn merge(operator: &mut Document) -> usize {
    if let Ok(inner) = operator.get_document_mut("embeddedDocument").and_then(|embedded| embedded.get_document_mut("operator")) {
        return merge(inner);
    }
    let Ok(compound) = operator.get_document_mut("compound") else {
        return 0;
    };
    let mut fired = 0;
    for name in ["filter", "must", "mustNot", "should"] {
        let clauses = compound.get_mut(name).map(|clauses| match clauses {
            Bson::Array(clauses) => clauses.as_mut_slice(),
            one => std::slice::from_mut(one),
        });
        fired += clauses.into_iter().flatten().filter_map(Bson::as_document_mut).map(merge).sum::<usize>();
    }
    if let Ok(filter) = compound.get_array_mut("filter") {
        let before = filter.len();
        merge_bounds(filter);
        fired += usize::from(filter.len() < before);
    }
    fired
}

/// Merges the first lower half of every kind with the first upper half of that kind, the second
/// with the second, and so on. The merged range takes the first place of the two.
fn merge_bounds(filter: &mut Vec<Bson>) {
    let halves: Vec<(usize, Half)> = filter.iter().enumerate().filter_map(|(at, clause)| Some((at, Half::of(clause)?))).collect();
    let mut gone = Vec::new();
    for (position, (at, lower)) in halves.iter().enumerate().filter(|(_, (_, half))| half.side == Side::Lower) {
        let same = |(_, half): &&(usize, Half)| half.key == lower.key;
        let nth = halves.iter().take(position).filter(same).filter(|(_, half)| half.side == Side::Lower).count();
        let Some((other, upper)) = halves.iter().filter(same).filter(|(_, half)| half.side == Side::Upper).nth(nth) else {
            continue;
        };
        let mut range = lower.range.clone();
        range.extend(upper.range.iter().filter(|(name, _)| name.starts_with("lt")).map(|(name, value)| (name.clone(), value.clone())));
        // Halves that contradict each other stay as they are.
        if bsonx::from_document::<Range>(&Context::root(), &range).is_ok()
            && let Some(first) = filter.get_mut(*at.min(other))
        {
            *first = bson::bson!({"range": range});
            gone.push(*at.max(other));
        }
    }
    let mut at = 0..;
    filter.retain(|_| at.next().is_none_or(|at| !gone.contains(&at)));
}

/// A `range` on one path with one bound, a number or a date.
struct Half {
    range: Document,
    side: Side,
    /// What two halves have to share: the path, the type and the facets they do not affect.
    key: (Bson, &'static str, Vec<Bson>),
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Lower,
    Upper,
}

impl Half {
    fn of(clause: &Bson) -> Option<Self> {
        let range = clause.as_document()?.get_document("range").ok()?;
        let bounds: Vec<(&str, Value)> =
            ["gt", "gte", "lt", "lte"].into_iter().filter_map(|name| Some((name, Value::of(range.get(name)?)?))).collect();
        let [(name, value)] = bounds.as_slice() else {
            return None;
        };
        let several = |name: &str| match range.get(name) {
            Some(Bson::Array(items)) => items.clone(),
            one => one.cloned().into_iter().collect(),
        };
        let mut paths = several("path");
        let path = paths.pop().filter(|_| paths.is_empty() && matches!(value.kind(), "NUMBER" | "DATE"))?;
        let mut facets = several("doesNotAffect");
        facets.sort_by_cached_key(Bson::to_string);
        facets.dedup();
        let side = if name.starts_with("gt") { Side::Lower } else { Side::Upper };
        Some(Self { range: range.clone(), side, key: (path, value.kind(), facets) })
    }
}

#[cfg(test)]
mod tests {
    use bson::{bson, doc};

    use super::*;

    #[rstest::rstest]
    #[case::two_halves(
        bson!([{"range": {"path": "n", "lt": 5}}, {"range": {"path": "m", "gt": 0}}, {"range": {"path": ["n"], "gte": 2}}]),
        bson!([{"range": {"path": ["n"], "gte": 2, "lt": 5}}, {"range": {"path": "m", "gt": 0}}]),
        1
    )]
    #[case::halves_pair_up_in_their_order(
        bson!([{"range": {"path": "n", "gt": 1}}, {"range": {"path": "n", "gt": 2}}, {"range": {"path": "n", "lt": 8}}, {"range": {"path": "n", "lt": 9}}]),
        bson!([{"range": {"path": "n", "gt": 1, "lt": 8}}, {"range": {"path": "n", "gt": 2, "lt": 9}}]),
        1
    )]
    #[case::a_contradiction(
        bson!([{"range": {"path": "n", "gt": 5}}, {"range": {"path": "n", "lt": 2}}]),
        bson!([{"range": {"path": "n", "gt": 5}}, {"range": {"path": "n", "lt": 2}}]),
        0
    )]
    #[case::strings(
        bson!([{"range": {"path": "n", "gt": "a"}}, {"range": {"path": "n", "lt": "b"}}]),
        bson!([{"range": {"path": "n", "gt": "a"}}, {"range": {"path": "n", "lt": "b"}}]),
        0
    )]
    #[case::inside_an_embedded_document(
        bson!([{"embeddedDocument": {"path": "e", "operator": {"compound": {"filter": [{"range": {"path": "e.n", "gt": 1}}, {"range": {"path": "e.n", "lt": 2}}]}}}}]),
        bson!([{"embeddedDocument": {"path": "e", "operator": {"compound": {"filter": [{"range": {"path": "e.n", "gt": 1, "lt": 2}}]}}}}]),
        1
    )]
    fn halves_of_a_range_become_one(#[case] filter: Bson, #[case] expected: Bson, #[case] fired: usize) {
        let mut operator = doc! {"compound": {"filter": filter}};
        assert_eq!(merge(&mut operator), fired);
        assert_eq!(operator, doc! {"compound": {"filter": expected}});
    }
}
