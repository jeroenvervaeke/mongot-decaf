//! Which buckets of a facet a document is in, and the plain facet counts
//! (`LuceneFacetContext`, `LuceneMetaResultsBuilder`, `BoundaryEncoder`).

use std::collections::{BTreeMap, BTreeSet};

use bson::{Bson, Document, doc};

use super::facet::{Facet, Facets, Kind};
use crate::engine::{DocId, Engine, FieldType, Matches, Reader, Value};
use crate::{java, overrides};

/// The column a facet reads, and the ranges its values fall in.
pub struct Grouping<'a> {
    column: String,
    values: Reader<'a>,
    ranges: Option<Ranges>,
}

/// The buckets one document is in. It is filled for one document after the other.
#[derive(Default)]
pub struct Found {
    /// The numbers of the buckets: positions of ranges, or ordinals of [`Reader::strings`].
    pub buckets: Vec<usize>,
    /// Whether a value is in no range, or there is no value for a range.
    pub outside: bool,
    /// The number of values the document has.
    pub values: usize,
}

/// The matches whose facets are counted, in document order: with their scores, or only the
/// documents when no hit needs a score.
pub trait Counted {
    fn total(&self) -> usize;
    fn contains(&self, doc: DocId) -> bool;
    fn docs(&self) -> impl Iterator<Item = DocId> + Clone + '_;
}

impl Counted for Matches {
    fn total(&self) -> usize {
        self.len()
    }

    fn contains(&self, doc: DocId) -> bool {
        self.binary_search_by_key(&doc, |(doc, _)| *doc).is_ok()
    }

    fn docs(&self) -> impl Iterator<Item = DocId> + Clone + '_ {
        self.iter().map(|(doc, _)| *doc)
    }
}

/// The matches without their scores.
impl Counted for crate::engine::Found {
    fn total(&self) -> usize {
        self.len()
    }

    fn contains(&self, doc: DocId) -> bool {
        crate::engine::Found::contains(self, doc)
    }

    fn docs(&self) -> impl Iterator<Item = DocId> + Clone + '_ {
        crate::engine::Found::docs(self)
    }
}

/// The buckets per facet, in the order of the query, each with its number of documents.
pub type Counts = Vec<(String, Vec<(Bson, i64)>)>;

/// Half-open ranges between the boundaries, on the scale of the column: numbers as Lucene orders
/// them in a long, dates as milliseconds.
pub struct Ranges {
    pub edges: Vec<i64>,
    int64: bool,
    of_dates: bool,
    /// A last boundary above every long also takes in the largest long.
    closed: bool,
}

/// How the empty ranges of a facet and the operator behind its counts are treated.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Counting {
    Filtered,
    /// Each facet ignores the operators that name it in `doesNotAffect`.
    Sideways,
}

impl Ranges {
    fn new(boundaries: &[Bson], int64: bool) -> Self {
        let edges = boundaries.iter().filter_map(Value::of).filter_map(|value| encode(&value, int64)).collect();
        #[expect(clippy::cast_precision_loss, clippy::as_conversions, reason = "Java compares with the long as a double")]
        let closed = int64 && matches!(boundaries.last(), Some(Bson::Double(last)) if *last > i64::MAX as f64);
        let of_dates = matches!(boundaries.first(), Some(Bson::DateTime(_)));
        Self { edges, int64, of_dates, closed }
    }

    fn position(&self, value: &Value) -> Option<usize> {
        let value = encode(value, self.int64)?;
        let (below, last) = (self.edges.partition_point(|edge| *edge <= value), self.edges.last()?);
        let at_end = self.closed && value == *last;
        (value < *last || at_end).then(|| below.checked_sub(1 + usize::from(at_end)))?
    }
}

/// A number or date as the long that its column keeps (`LuceneDoubleConversionUtils`): NaN is
/// below every other number.
fn encode(value: &Value, int64: bool) -> Option<i64> {
    let sortable = |double: f64| if double.is_nan() { i64::MIN + 1 } else { Value::Double(double).key() };
    match (value, value.number()) {
        (Value::Date(millis), _) => Some(*millis),
        (Value::Double(double), _) if int64 && double.is_nan() => Some(i64::MIN),
        (_, Some((long, double))) => Some(if int64 { long } else { sortable(double) }),
        _ => None,
    }
}

impl<'a> Grouping<'a> {
    /// The grouping of a plain facet, or why its field cannot be faceted on
    /// (`LuceneFacetContext.validateDefinition`).
    fn of_facet(engine: &'a Engine, facet: &Facet, return_scope: Option<&str>) -> Result<Self, String> {
        let scope = facet.scope.as_ref().map_or(return_scope, |scope| Some(scope.path.as_str()));
        let types = engine.types(&facet.path, scope);
        let find = |wanted: fn(&FieldType) -> bool| types.iter().find(|kind| wanted(kind));
        let number = find(|kind| matches!(kind, FieldType::Number(_)));
        let (name, kind) = match facet.kind {
            Kind::String => {
                ("token", find(|kind| matches!(kind, FieldType::StringFacet)).or(find(|kind| matches!(kind, FieldType::Token(_)))))
            }
            Kind::Date => ("date", find(|kind| matches!(kind, FieldType::Date)).or(find(|kind| matches!(kind, FieldType::DateFacet)))),
            Kind::Number => {
                let own = types.iter().find(|kind| match (kind, number) {
                    (FieldType::NumberFacet(facet), Some(FieldType::Number(number))) => facet != number,
                    (FieldType::NumberFacet(_), _) => true,
                    _ => false,
                });
                ("number", own.or(number))
            }
        };
        // Embedded documents have no columns of the facet types.
        let plain = scope.and_then(|_| match facet.kind {
            Kind::String => find(|kind| matches!(kind, FieldType::Token(_))),
            Kind::Date => find(|kind| matches!(kind, FieldType::Date)),
            Kind::Number => number,
        });
        let path = &facet.path;
        let kind = plain.or(kind).ok_or_else(|| match scope {
            Some(scope) => format!("Cannot facet on field \"{path}\" at embedded path \"{scope}\" because it was not indexed as a \"{name}\" field under that path."),
            None => format!("Cannot facet on field \"{path}\" because it was not indexed as a \"{name}\" field of a document type. If \"{path}\" is indexed inside an embeddedDocuments field, add an embeddedDocument block to the facet to scope to that path; otherwise index it as a document-level \"{name}\" field."),
        })?;
        if let (FieldType::StringFacet | FieldType::NumberFacet(_) | FieldType::DateFacet, Some(scope)) = (kind, scope) {
            let faceting = if facet.kind == Kind::String { "string" } else { name };
            return Err(format!(
                "Field '{path}' at embeddedDocument path '{scope}' must be indexed as type '{name}' to perform {faceting} faceting."
            ));
        }
        let grouping = Self::new(engine, facet, kind);
        let edges = grouping.edges();
        if edges.iter().collect::<BTreeSet<_>>().len() < edges.len() {
            return Err("Cannot use multiple consecutive boundaries that resolve to the same number.  This can happen when resolving very large or very small numbers, depending on the chosen representation for the field.".to_owned());
        }
        Ok(grouping)
    }

    pub fn new(engine: &'a Engine, facet: &Facet, kind: &FieldType) -> Self {
        let int64 = matches!(kind, FieldType::Number(number) | FieldType::NumberFacet(number) if number.is_int64());
        let ranges = (facet.kind != Kind::String).then(|| Ranges::new(&facet.boundaries, int64));
        let column = kind.column(&facet.path);
        Self { values: engine.reader(&column), column, ranges }
    }

    /// The boundaries on the scale of the column; none for a string facet.
    pub fn edges(&self) -> &[i64] {
        self.ranges.as_ref().map_or(&[], |ranges| &ranges.edges)
    }

    /// Finds the buckets of a document that is made up of `docs`.
    pub fn find(&self, docs: &[DocId], found: &mut Found) {
        found.buckets.clear();
        (found.outside, found.values) = (false, 0);
        if let Some(ranges) = &self.ranges {
            for doc in docs {
                let before = found.values;
                // A field can have dates next to numbers, and a facet counts one of them.
                let own = |value: &Value| *value != Value::Null && matches!(value, Value::Date(_)) == ranges.of_dates;
                for value in self.values.values(*doc).filter(|value| own(value)) {
                    found.values += 1;
                    match ranges.position(&value) {
                        Some(position) => found.buckets.push(position),
                        None => found.outside = true,
                    }
                }
                found.outside |= found.values == before;
            }
        } else {
            found.buckets.extend(docs.iter().flat_map(|doc| self.values.strings(*doc)));
        }
        if found.buckets.len() > 1 {
            found.buckets.sort_unstable();
            found.buckets.dedup();
        }
        if self.ranges.is_none() {
            found.values = found.buckets.len();
        }
    }

    /// Counts the documents of `hits`, in document order, each on its own.
    fn tally(&self, hits: &impl Counted, tally: &mut Tally) {
        match self.ranges {
            None => self.values.tally_strings(hits.docs(), &mut tally.counts),
            Some(_) => hits.docs().for_each(|doc| tally.add(self, &[doc])),
        }
    }

    /// How many buckets [`Grouping::find`] has numbers for.
    pub fn len(&self) -> usize {
        self.ranges.as_ref().map_or_else(|| self.values.ordinals(), |ranges| ranges.edges.len().saturating_sub(1))
    }

    /// The string that a bucket stands for.
    pub fn string(&self, bucket: usize) -> &'a str {
        self.values.string(bucket).unwrap_or_default()
    }
}

/// Every facet with the number of documents per bucket, in the order of the query. `all` also
/// lists the strings beyond the size of a facet, for a merge with other shards.
/// `return_scope` is the path of the embedded documents that the hits are.
pub fn count(facets: &Facets, engine: &Engine, return_scope: Option<&str>, hits: &impl Counted, all: bool) -> Result<Counts, String> {
    let groupings: Vec<Grouping> =
        facets.facets.iter().map(|(_, facet)| Grouping::of_facet(engine, facet, return_scope)).collect::<Result<_, _>>()?;
    let scoped = facets.facets.iter().any(|(_, facet)| facet.scope.is_some());
    let sideways = overrides::dynamic_feature_flag("mongot.featureFlag.enableDrillSidewaysFaceting").unwrap_or(false);
    let counting = if sideways && facets.drills_sideways() { Counting::Sideways } else { Counting::Filtered };
    if scoped && counting == Counting::Sideways {
        return Err("embeddedDocument-scoped facets are not supported together with drill-sideways (doesNotAffect) faceting. Remove the doesNotAffect option from the operator, or the embeddedDocument block from the facet.".to_owned());
    }
    check_enabled(facets, &groupings, counting)?;
    let count = |((name, facet), grouping): (&(String, Facet), &Grouping)| {
        let mut tally = Tally { counts: vec![0; grouping.len()], outside: 0, found: Found::default() };
        match (&facet.scope, counting) {
            (Some(scope), _) => {
                let children = scope.children(engine)?;
                children.iter().filter(|(root, _)| hits.contains(**root)).for_each(|(_, children)| tally.add(grouping, children));
            }
            (None, Counting::Filtered) => grouping.tally(hits, &mut tally),
            (None, Counting::Sideways) => {
                let operator = facets.operator_without(name).map_err(|e| e.to_string())?;
                let matches = super::built(operator.as_deref(), engine, return_scope)?.found_in(engine, None);
                grouping.tally(&matches, &mut tally);
            }
        }
        Ok::<_, String>((name.clone(), facet.count(grouping, &tally, hits.total(), counting, all)))
    };
    let mut counts: Counts = facets.facets.iter().zip(&groupings).map(count).collect::<Result<_, _>>()?;
    if all {
        // The rows for mongos come per kind of field, each kind from a `HashMap`.
        let kind = |name: &str| {
            let own = facets.facets.iter().zip(&groupings).find(|((own, _), _)| own == name);
            own.map(|((_, facet), grouping)| (facet.kind == Kind::String, on_tokens(facet, grouping)))
        };
        counts.sort_by_cached_key(|(name, _)| (kind(name), java::hash_slot(name, facets.facets.len())));
    }
    Ok(counts)
}

/// Whether a string facet reads a `token` field, and not a `stringFacet` one.
fn on_tokens(facet: &Facet, grouping: &Grouping) -> bool {
    facet.kind == Kind::String && grouping.column == facet.path
}

/// The number of documents per bucket.
struct Tally {
    counts: Vec<i64>,
    outside: i64,
    found: Found,
}

impl Tally {
    /// Counts a document that is made up of `docs`.
    fn add(&mut self, grouping: &Grouping, docs: &[DocId]) {
        grouping.find(docs, &mut self.found);
        self.outside += i64::from(self.found.outside);
        for bucket in &self.found.buckets {
            self.counts.get_mut(*bucket).into_iter().for_each(|count| *count += 1);
        }
    }
}

/// Fails for facets that a feature flag turns off.
fn check_enabled(facets: &Facets, groupings: &[Grouping], counting: Counting) -> Result<(), String> {
    let (scoped, unscoped): (Vec<_>, Vec<_>) = facets.facets.iter().zip(groupings).partition(|((_, facet), _)| facet.scope.is_some());
    if !scoped.is_empty() && !overrides::dynamic_feature_flag("mongot.featureFlag.enableEmbeddedScopedFacet").unwrap_or(true) {
        return Err("embeddedDocument-scoped facets are not enabled. Please contact support.".to_owned());
    }
    if overrides::feature_flag("enableFacetingOverTokenFields").unwrap_or(true) || counting == Counting::Sideways {
        return Ok(());
    }
    let names: Vec<&str> =
        unscoped.iter().filter(|((_, facet), grouping)| on_tokens(facet, grouping)).map(|((name, _), _)| name.as_str()).collect();
    if !names.is_empty() {
        return Err(format!(
            "Faceting over token fields is not enabled. Facets [{}] are indexed as tokens. Please remove them from this query, or index the fields as stringFacet",
            names.join(", ")
        ));
    }
    match scoped.iter().find(|((_, facet), grouping)| on_tokens(facet, grouping)) {
        Some(((_, facet), _)) => {
            Err(format!("Faceting over token fields is not enabled. Facet path '{}' is indexed as a token.", facet.path))
        }
        None => Ok(()),
    }
}

impl Facet {
    /// The documents per bucket, of which `total` match the query.
    fn count(&self, grouping: &Grouping, tally: &Tally, total: usize, counting: Counting, all: bool) -> Vec<(Bson, i64)> {
        if self.kind == Kind::String {
            // Every segment has numbers of its own for the strings.
            let mut terms: BTreeMap<&str, i64> = BTreeMap::new();
            for (bucket, count) in tally.counts.iter().enumerate().filter(|(_, count)| **count > 0) {
                *terms.entry(grouping.string(bucket)).or_default() += count;
            }
            let mut terms: Vec<(&str, i64)> = terms.into_iter().collect();
            if !on_tokens(self, grouping) {
                // A `stringFacet` field keeps no empty strings, and a token field does.
                terms.retain(|(term, _)| !term.is_empty());
            }
            if !all {
                // The largest count first; equal counts stay in the order of their values.
                terms.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
                terms.truncate(usize::try_from(self.num_buckets).unwrap_or(usize::MAX));
            }
            // An empty string takes the place of another one but is not shown.
            let hides_empty = all || (self.scope.is_none() && counting == Counting::Filtered);
            return terms
                .into_iter()
                .filter(|(term, _)| !hides_empty || !term.is_empty())
                .map(|(term, count)| (term.into(), count))
                .collect();
        }
        // The default bucket of root documents is what the ranges leave of the total, so a
        // document in several ranges is subtracted for each of them.
        let left = || i64::try_from(total).unwrap_or(i64::MAX) - tally.counts.iter().sum::<i64>();
        let default = if self.scope.is_some() { tally.outside } else { left() };
        let in_ranges = tally.counts.len();
        let counts = tally.counts.iter().copied().chain([default]);
        let buckets = self.range_keys().zip(counts).enumerate();
        // Drill-sideways counts leave out the empty ranges.
        let shown = buckets.filter(|(at, (_, count))| counting == Counting::Filtered || *at == in_ranges || *count > 0);
        shown.map(|(_, bucket)| bucket).collect()
    }
}

/// `{name: {buckets: [{_id, count}]}}`, with the facets where the reference's `HashMap` has them.
pub fn to_document(mut counts: Counts) -> Document {
    let size = counts.len();
    counts.sort_by_key(|(name, _)| java::hash_slot(name, size));
    let bucket = |(id, count): (Bson, i64)| doc! {"_id": id, "count": count};
    let facet = |(name, buckets): (String, Vec<_>)| (name, doc! {"buckets": buckets.into_iter().map(bucket).collect::<Vec<_>>()}.into());
    counts.into_iter().map(facet).collect()
}

/// A row per bucket, for mongos to merge with those of other shards.
pub fn to_rows(counts: Counts) -> Vec<Document> {
    let rows = |(name, buckets): (String, Vec<(Bson, i64)>)| {
        let row = move |(id, count)| doc! {"type": "facet", "tag": &name, "bucket": id, "count": count};
        buckets.into_iter().map(row)
    };
    counts.into_iter().flat_map(rows).collect()
}

#[cfg(test)]
mod tests;
