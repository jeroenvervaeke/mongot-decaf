//! The `facet` collector as it is in a query: its operator and its facets, each with the metrics
//! or the one facet nested in it (`index/query/collectors/FacetCollector`, `AggregationCollector`).

mod sideways;

use bson::{Bson, Document, doc};
use serde::Deserialize;

use crate::bsonx::{self, Context, ParseError, Parsed, Raw};
use crate::engine::Value;
use crate::java;
use crate::overrides::dynamic_feature_flag;
use crate::query::embedded::Scope;
use crate::query::{Operator, parse_operator};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Date,
    Number,
    String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Operation {
    Avg,
    Count,
    First,
    Last,
    Max,
    Min,
    Sum,
}

/// A number computed over the documents of a bucket. Only `count` has no path.
#[derive(Debug)]
pub struct Metric {
    pub operation: Operation,
    pub path: String,
}

/// What each bucket of a facet holds.
#[derive(Debug)]
pub enum Content {
    Metrics(Vec<(String, Metric)>),
    Nested(Box<(String, Facet)>),
}

/// One facet: it groups documents by the values of a string field, or by the ranges between the
/// boundaries of a number or date field.
#[derive(Debug)]
pub struct Facet {
    pub kind: Kind,
    pub path: String,
    /// The most buckets of a string facet.
    pub num_buckets: u32,
    pub boundaries: Vec<Bson>,
    /// The bucket for the documents that are in no range.
    pub default: Option<String>,
    pub scope: Option<Scope>,
    pub content: Content,
}

/// How the facets of a query are computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A count per bucket.
    Counts,
    /// The metrics and nested facets of search aggregation, for every facet as soon as one asks
    /// for them.
    Aggregation,
}

#[derive(Debug)]
pub struct Facets {
    /// The operator whose matches are counted; every document without one.
    pub operator: Option<Box<dyn Operator>>,
    /// The document `operator` was read from.
    pub operator_document: Document,
    pub facets: Vec<(String, Facet)>,
    pub mode: Mode,
}

#[derive(Debug, Deserialize)]
struct Collector {
    operator: Option<Raw>,
    facets: Raw,
}

#[derive(Debug, Deserialize)]
#[serde(rename = "allowUnknownFields", rename_all = "camelCase")]
struct Fields {
    #[serde(rename = "type")]
    kind: Kind,
    path: String,
    num_buckets: Option<Raw>,
    default: Option<String>,
    boundaries: Option<Vec<Raw>>,
    embedded_document: Option<Scope>,
    aggregations: Option<Raw>,
    facets: Option<Raw>,
}

#[derive(Debug, Deserialize)]
struct MetricFields {
    #[serde(rename = "type")]
    operation: Operation,
    path: Option<String>,
}

impl Facets {
    pub fn parse(context: &Context, collector: &Document) -> Parsed<Self> {
        let Collector { operator, facets: Raw(facets) } = bsonx::from_document(context, collector)?;
        let operator_document = match operator {
            Some(Raw(Bson::Document(operator))) => Some(operator),
            Some(Raw(other)) => return Err(context.child("operator").unexpected_type("document", &other)),
            None => None,
        };
        let context_of_operator = context.child("operator");
        if operator_document.as_ref().is_some_and(|operator| operator.contains_key("vectorSearch")) {
            return Err(context_of_operator.error("Facets are not supported with the 'vectorSearch' operator."));
        }
        let operator = operator_document.as_ref().map(|operator| parse_operator(&context_of_operator, operator)).transpose()?;
        let nodes = facets.as_document().into_iter().flat_map(Document::values).filter_map(Bson::as_document);
        let aggregates = |node: &Document| node.contains_key("aggregations") || node.contains_key("facets");
        let mode = if nodes.into_iter().any(aggregates) { Mode::Aggregation } else { Mode::Counts };
        let mut facets = map(&context.child("facets"), &facets, |context, value| Facet::parse(context, value, mode))?;
        if mode == Mode::Counts {
            // The reference keeps these in a `HashMap`, whose order its replies and errors show.
            let count = facets.len();
            facets.sort_by_key(|(name, _)| java::hash_slot(name, count));
        }
        Ok(Self { operator, operator_document: operator_document.unwrap_or_default(), facets, mode })
    }

    pub fn uses_first_or_last(&self) -> bool {
        self.facets.iter().any(|(_, facet)| facet.metrics().iter().any(|(_, metric)| metric.operation.reads_order()))
    }
}

/// Reads a document that maps names to values and has at least one.
fn map<T>(context: &Context, value: &Bson, read: impl Fn(&Context, &Bson) -> Parsed<T>) -> Parsed<Vec<(String, T)>> {
    let entries = value.as_document().ok_or_else(|| context.unexpected_type("document", value))?;
    let read = entries.iter().map(|(name, value)| Ok((name.clone(), read(&context.child(name), value)?)));
    let read: Vec<_> = read.collect::<Parsed<_>>()?;
    if read.is_empty() { Err(context.error("cannot be empty")) } else { Ok(read) }
}

impl Operation {
    /// Whether the metric depends on the order of the documents.
    pub fn reads_order(self) -> bool {
        matches!(self, Self::First | Self::Last)
    }
}

impl Metric {
    fn parse(context: &Context, value: &Bson) -> Parsed<Self> {
        let MetricFields { operation, path } = bsonx::with_value(context, value)?;
        let name = format!("{operation:?}").to_lowercase();
        match (operation, path) {
            (Operation::Count, Some(_)) => Err(context.error("metric of type 'count' does not take a path")),
            (Operation::Count, None) => Ok(Self { operation, path: String::new() }),
            (_, Some(path)) => Ok(Self { operation, path }),
            (_, None) => Err(context.error(format!("metric of type '{name}' requires a path"))),
        }
    }
}

impl Facet {
    fn parse(context: &Context, value: &Bson, mode: Mode) -> Parsed<Self> {
        let fields: Fields = bsonx::with_value(context, value)?;
        let most = if dynamic_feature_flag("mongot.featureFlag.enable10kBucketLimit").unwrap_or(false) { 10_000 } else { 1000 };
        let num_buckets = |given: &Raw| -> Parsed<u32> {
            let own = context.child("numBuckets");
            let count = bsonx::int32(&own, &given.0)?;
            let within = u32::try_from(count).ok().filter(|count| (1..=most).contains(count));
            within.ok_or_else(|| own.error(format!("must be within bounds [1..{most}]")))
        };
        let num_buckets = fields.num_buckets.as_ref().map(num_buckets).transpose()?.unwrap_or(10);
        let boundaries = match (fields.kind, &fields.boundaries) {
            (Kind::String, _) => Vec::new(),
            (_, None) => return Err(context.child("boundaries").error("is required")),
            (kind, Some(values)) => boundaries(&context.child("boundaries"), kind, values, most)?,
        };
        if fields.kind != Kind::String && fields.default.as_deref() == Some("") {
            return Err(context.child("default").error("cannot be empty"));
        }
        let metrics = |value: &Raw| map(&context.child("aggregations"), &value.0, Metric::parse);
        let metrics = fields.aggregations.as_ref().map(metrics).transpose()?;
        let nested = |value: &Raw| map(&context.child("facets"), &value.0, |context, value| Self::parse(context, value, mode));
        let mut nested = fields.facets.as_ref().map(nested).transpose()?.unwrap_or_default();
        let content = match (metrics, nested.pop()) {
            (Some(_), Some(_)) => {
                return Err(context.error("facet cannot have both aggregations and nested facets; aggregations are leaf-only"));
            }
            (None, Some(_)) if !nested.is_empty() => {
                return Err(context.error(
                    "facet cannot have more than one nested facet branch; multiple branches at an intermediate level are not yet supported",
                ));
            }
            (None, Some(nested)) => Content::Nested(Box::new(nested)),
            (Some(metrics), None) => Content::Metrics(metrics),
            (None, None) => Content::Metrics(vec![("count".to_owned(), Metric { operation: Operation::Count, path: String::new() })]),
        };
        let own: &[&str] = if fields.kind == Kind::String { &["numBuckets"] } else { &["boundaries", "default"] };
        let shared: &[&str] = match mode {
            Mode::Counts => &["embeddedDocument", "path", "type"],
            Mode::Aggregation => &["aggregations", "embeddedDocument", "facets", "path", "type"],
        };
        let document = value.as_document().ok_or_else(|| context.unexpected_type("document", value))?;
        bsonx::reject_unknown(context, document, &[own, shared].concat())?;
        Ok(Self {
            kind: fields.kind,
            path: fields.path,
            num_buckets,
            boundaries,
            default: fields.default,
            scope: fields.embedded_document,
            content,
        })
    }

    pub fn nested(&self) -> Option<&(String, Facet)> {
        match &self.content {
            Content::Nested(nested) => Some(nested),
            Content::Metrics(_) => None,
        }
    }

    /// This facet and the ones nested in it, from the outside in.
    pub fn levels(&self) -> impl Iterator<Item = &Facet> {
        std::iter::successors(Some(self), |facet| facet.nested().map(|(_, facet)| facet))
    }

    /// The metrics of the innermost facet.
    pub fn metrics(&self) -> &[(String, Metric)] {
        match &self.content {
            Content::Metrics(metrics) => metrics,
            Content::Nested(nested) => nested.1.metrics(),
        }
    }

    /// The keys of the buckets that a number or date facet always has, in order.
    pub fn range_keys(&self) -> impl Iterator<Item = Bson> {
        let ranges = self.boundaries.len().saturating_sub(1);
        let default = self.default.iter().map(|name| Bson::from(name.as_str()));
        self.boundaries.iter().take(ranges).cloned().chain(default)
    }
}

fn boundaries(context: &Context, kind: Kind, values: &[Raw], most: u32) -> Parsed<Vec<Bson>> {
    let valid = |value: &Bson| match kind {
        Kind::Date => matches!(value, Bson::DateTime(_)),
        _ => matches!(value, Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_)),
    };
    if let Some(at) = values.iter().position(|Raw(value)| !valid(value)) {
        let error: fn(&Context, &str) -> ParseError = |context, expected| context.error(format!("must be a {expected}"));
        return Err(error(&context.element(at), if kind == Kind::Date { "date time" } else { "number" }));
    }
    if !u32::try_from(values.len()).is_ok_and(|len| (2..=most).contains(&len)) {
        return Err(context.error(format!("size must be within bounds: [2..{most}]")));
    }
    let ascending = |pair: &[Raw]| {
        let [low, high] = pair else { return true };
        let order = Value::of(&low.0).zip(Value::of(&high.0)).and_then(|(low, high)| low.compare(&high));
        order == Some(std::cmp::Ordering::Less)
    };
    if !values.windows(2).all(ascending) {
        let what = if kind == Kind::Date { "dates" } else { "numbers" };
        return Err(context.error(format!("must be distinct {what} in ascending order")));
    }
    Ok(values.iter().map(|Raw(value)| value.clone()).collect())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(doc! {"operator": {"exists": {"path": "a"}}}, "\"facet.facets\" is required")]
    #[case(doc! {"facets": {}}, "\"facet.facets\" cannot be empty")]
    #[case(doc! {"facets": {"g": {"type": "token", "path": "g"}}}, "\"facet.facets.g.type\" must be one of [date, number, string]")]
    #[case(doc! {"facets": {"g": {"type": "string"}}}, "\"facet.facets.g.path\" is required")]
    #[case(doc! {"facets": {"g": {"type": "string", "path": "g", "numBuckets": 0}}}, "\"facet.facets.g.numBuckets\" must be within bounds [1..1000]")]
    #[case(doc! {"facets": {"p": {"type": "number", "path": "p", "boundaries": [1]}}}, "\"facet.facets.p.boundaries\" size must be within bounds: [2..1000]")]
    #[case(doc! {"facets": {"p": {"type": "number", "path": "p", "boundaries": [1, 1.0, 2]}}}, "\"facet.facets.p.boundaries\" must be distinct numbers in ascending order")]
    #[case(doc! {"facets": {"d": {"type": "date", "path": "d", "boundaries": [1, 2]}}}, "\"facet.facets.d.boundaries[0]\" must be a date time")]
    #[case(doc! {"facets": {"p": {"type": "number", "path": "p", "boundaries": [0, 1], "default": ""}}}, "\"facet.facets.p.default\" cannot be empty")]
    #[case(doc! {"facets": {"p": {"type": "number", "path": "p", "boundaries": [0, 1], "numBuckets": 2}}}, "\"facet.facets.p\" unrecognized field \"numBuckets\". Expected fields are: boundaries, default, embeddedDocument, path, type")]
    #[case(doc! {"facets": {"g": {"type": "string", "path": "g", "aggregations": {"s": {"type": "sum"}}}}}, "\"facet.facets.g.aggregations.s\" metric of type 'sum' requires a path")]
    fn rejects_a_malformed_collector(#[case] collector: Document, #[case] message: &str) {
        let error = Facets::parse(&Context::root().child("facet"), &collector).unwrap_err();
        assert_eq!(error.to_string(), message);
    }
}
