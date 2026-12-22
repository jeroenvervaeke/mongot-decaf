//! The `filter` and `parentFilter` of `$vectorSearch`: MQL-style clauses over the filterable
//! paths of an index (`index/query/operators/mql`).

use std::ops::Bound;

use bson::{Bson, Document};

use super::typed_value::{Point, Scalar};
use crate::bsonx::{self, Context, Parsed};
use crate::definition::AUTO_EMBED_ROOT;
use crate::engine::{self, Engine, Occur, Query, Value};

/// The operators of a path, in the order the reference lists them.
const OPERATORS: [&str; 10] = ["$gt", "$gte", "$lt", "$lte", "$eq", "$ne", "$in", "$nin", "$exists", "$not"];

#[derive(Debug)]
pub enum Clause {
    All(Vec<Clause>),
    Any(Vec<Clause>),
    None(Vec<Clause>),
    Path(String, Vec<Predicate>),
}

/// What the values at a path must satisfy.
#[derive(Debug)]
pub enum Predicate {
    /// Some value equals one of these.
    In(Vec<Value>),
    /// Some value lies between these bounds.
    Range(Bound<Value>, Bound<Value>),
    Exists(bool),
    Not(Vec<Predicate>),
}

impl Clause {
    /// `Clause.fromBson`: the keys of a document are clauses that must all hold.
    pub fn parse(context: &Context, value: &Bson) -> Parsed<Self> {
        let Bson::Document(document) = value else {
            return Err(context.error("filter must be a document"));
        };
        let clause = |(key, value): (&String, &Bson)| {
            Ok(match (key.as_str(), value) {
                ("$and", _) => Self::All(clauses(context, value)?),
                ("$or", _) => Self::Any(clauses(context, value)?),
                ("$nor", _) => Self::None(clauses(context, value)?),
                (_, Bson::Document(operators)) if operators.keys().any(|key| key.starts_with('$')) => {
                    Self::Path(key.clone(), predicates(&context.child(key), operators)?)
                }
                _ => Self::Path(key.clone(), vec![Predicate::equal(operand(context, value)?)]),
            })
        };
        document.iter().map(clause).collect::<Parsed<_>>().map(Self::All)
    }

    /// The paths the clause compares.
    pub fn paths(&self) -> Vec<&str> {
        match self {
            Self::All(clauses) | Self::Any(clauses) | Self::None(clauses) => clauses.iter().flat_map(Self::paths).collect(),
            Self::Path(path, _) => vec![path],
        }
    }

    /// The query for the documents that match, or why the index cannot answer it
    /// (`MappingCompatibilityValidator`).
    pub fn query(&self, index: &Engine) -> Result<Query, String> {
        let all = |clauses: &[Clause]| clauses.iter().map(|clause| clause.query(index)).collect::<Result<Vec<_>, _>>();
        Ok(match self {
            Self::All(clauses) => every(all(clauses)?),
            Self::Any(clauses) => Query::compose(all(clauses)?, Occur::Should),
            Self::None(clauses) => none(all(clauses)?),
            Self::Path(path, predicates) => every(predicates.iter().map(|p| p.query(path, index)).collect::<Result<_, _>>()?),
        })
    }
}

/// A valid filter as the reference writes it: every value has its operator, and the integers of a
/// range are 64-bit.
pub fn canonical(filter: &Document) -> Document {
    let clause = |(key, value): (&String, &Bson)| {
        let canonical = match value {
            Bson::Array(clauses) if key.starts_with('$') => {
                Bson::Array(clauses.iter().filter_map(Bson::as_document).map(|clause| canonical(clause).into()).collect())
            }
            Bson::Document(operators) if operators.keys().any(|key| key.starts_with('$')) => canonical_operators(operators).into(),
            value => bson::doc! {"$eq": value}.into(),
        };
        (key.clone(), canonical)
    };
    filter.iter().map(clause).collect()
}

fn canonical_operators(operators: &Document) -> Document {
    let operator = |(key, value): (&String, &Bson)| {
        let value = match (key.as_str(), value) {
            ("$gt" | "$gte" | "$lt" | "$lte", Bson::Int32(value)) => i64::from(*value).into(),
            ("$not", Bson::Document(negated)) => canonical_operators(negated).into(),
            (_, value) => value.clone(),
        };
        (key.clone(), value)
    };
    operators.iter().map(operator).collect()
}

impl Predicate {
    fn equal(value: Value) -> Self {
        Self::Range(Bound::Included(value.clone()), Bound::Included(value))
    }

    fn query(&self, path: &str, index: &Engine) -> Result<Query, String> {
        let typed = |predicate| Ok(Query::Typed(path.to_owned(), predicate));
        match self {
            Self::Not(negated) => Ok(none(vec![every(negated.iter().map(|p| p.query(path, index)).collect::<Result<_, _>>()?)])),
            Self::Exists(wanted) => {
                check(index, path, None)?;
                let exists = Query::Exists(path.to_owned());
                Ok(if *wanted { exists } else { none(vec![exists]) })
            }
            Self::In(values) => {
                check(index, path, values.first())?;
                typed(engine::Predicate::In(values.iter().map(|value| index.normalized(path, value)).collect::<Result<_, _>>()?))
            }
            Self::Range(lower, upper) => {
                let bound = |bound: &Bound<Value>| match bound {
                    Bound::Included(value) => {
                        check(index, path, Some(value)).and_then(|()| index.normalized(path, value)).map(Bound::Included)
                    }
                    Bound::Excluded(value) => {
                        check(index, path, Some(value)).and_then(|()| index.normalized(path, value)).map(Bound::Excluded)
                    }
                    Bound::Unbounded => Ok(Bound::Unbounded),
                };
                typed(engine::Predicate::Range(bound(lower)?, bound(upper)?))
            }
        }
    }
}

/// Fails unless `path` is indexed for comparisons with `value`, or at all without one.
fn check(index: &Engine, path: &str, value: Option<&Value>) -> Result<(), String> {
    if index
        .vectors
        .schema
        .fields
        .iter()
        .any(|field| field.of_text && field.path.strip_prefix(AUTO_EMBED_ROOT).and_then(|own| own.strip_prefix('.')) == Some(path))
    {
        return Err(format!(
            "Field '{path}' uses automated embeddings and cannot be used in filters. To filter on it, index the field you filter on with a \
             non-autoEmbed type, such as a separate filter field."
        ));
    }
    if index.is_filterable(path, value) || value == Some(&Value::Null) {
        return Ok(());
    }
    let noun = if index.vectors.schema.typed_filters { value.map_or("token", kind) } else { "filter" };
    Err(format!("Path '{path}' needs to be indexed as {noun}"))
}

/// The documents that match every query.
fn every(queries: Vec<Query>) -> Query {
    if queries.is_empty() { Query::MatchAll } else { Query::compose(queries, Occur::Filter) }
}

/// The documents that match none of the queries.
fn none(queries: Vec<Query>) -> Query {
    let excluded = queries.into_iter().map(|query| (Occur::MustNot, query));
    Query::Boolean(std::iter::once((Occur::Filter, Query::MatchAll)).chain(excluded).collect())
}

/// The clauses of `$and`, `$or` or `$nor`; an error names the filter itself.
fn clauses(context: &Context, value: &Bson) -> Parsed<Vec<Clause>> {
    let items = value.as_array().ok_or_else(|| context.unexpected_type("array", value))?;
    if items.is_empty() {
        return Err(context.error("cannot be empty"));
    }
    items.iter().map(|item| Clause::parse(context, item)).collect()
}

/// `MqlFilterOperatorList.fromBson`: at least one operator, and nothing but operators.
fn predicates(context: &Context, operators: &Document) -> Parsed<Vec<Predicate>> {
    if !operators.keys().any(|key| OPERATORS.contains(&key.as_str())) {
        return Err(context.error(format!("at least one of [{}] must be present", OPERATORS.join(", "))));
    }
    let mut unknown: Vec<String> =
        operators.keys().filter(|key| !OPERATORS.contains(&key.as_str())).map(|key| format!("\"{key}\"")).collect();
    unknown.sort_unstable();
    let named = match unknown.as_slice() {
        [] => None,
        [one] => Some(format!("field {one}")),
        many => Some(format!("fields [{}]", many.join(", "))),
    };
    if let Some(named) = named {
        let mut expected = OPERATORS;
        expected.sort_unstable();
        return Err(context.error(format!("unrecognized {named}. Expected fields are: {}", expected.join(", "))));
    }
    let predicate = |(key, value): (&String, &Bson)| {
        let context = context.child(key);
        Ok(match key.as_str() {
            "$exists" => Predicate::Exists(value.as_bool().ok_or_else(|| context.unexpected_type("boolean", value))?),
            "$not" => {
                let negated = value.as_document().ok_or_else(|| context.unexpected_type("document", value))?;
                Predicate::Not(predicates(&context, negated)?)
            }
            "$in" => Predicate::In(operands(&context, value)?),
            "$nin" => Predicate::Not(vec![Predicate::In(operands(&context, value)?)]),
            "$ne" => Predicate::Not(vec![Predicate::equal(operand(&context, value)?)]),
            "$gt" => Predicate::Range(Bound::Excluded(bound(&context, value)?), Bound::Unbounded),
            "$gte" => Predicate::Range(Bound::Included(bound(&context, value)?), Bound::Unbounded),
            "$lt" => Predicate::Range(Bound::Unbounded, Bound::Excluded(bound(&context, value)?)),
            "$lte" => Predicate::Range(Bound::Unbounded, Bound::Included(bound(&context, value)?)),
            _ => Predicate::equal(operand(&context, value)?),
        })
    };
    operators.iter().map(predicate).collect()
}

/// The values of `$in` and `$nin` (`InOperator.java`).
fn operands(context: &Context, value: &Bson) -> Parsed<Vec<Value>> {
    let items = value.as_array().ok_or_else(|| context.unexpected_type("array", value))?;
    let values = items.iter().enumerate().map(|(index, item)| operand(&context.element(index), item)).collect::<Parsed<Vec<Value>>>()?;
    match values.as_slice() {
        [] => Err(context.error("cannot be empty")),
        [first, rest @ ..] if rest.iter().any(|value| kind(value) != kind(first)) => {
            Err(context.error("must have elements of the same type"))
        }
        _ => Ok(values),
    }
}

/// A value a filter can compare with (`operators/value/Value.java`).
fn operand(context: &Context, value: &Bson) -> Parsed<Value> {
    Value::of(value).ok_or_else(|| match value {
        Bson::Binary(_) => context.error("binary value must be UUID subtype 4"),
        _ => context.unexpected_type("boolean, objectId, number, string, date, uuid, or null", value),
    })
}

/// The bound of an open range, read as a point: a document is a GeoJSON point, which cannot be a
/// bound, and neither can `null` (`OpenRangeBoundComparisonOperator.java:45-49`).
fn bound(context: &Context, value: &Bson) -> Parsed<Value> {
    match bsonx::with_value(context, value)? {
        Point::Value(Scalar(value)) if value != Value::Null => Ok(value),
        Point::Value(_) => Err(context.error("Type is not supported: NULL")),
        Point::Geo(_) => Err(context.error("Type is not supported: GEO")),
    }
}

/// The type a search index must index a path as to compare it with the value.
fn kind(value: &Value) -> &'static str {
    match value {
        Value::Boolean(_) => "boolean",
        Value::ObjectId(_) => "objectId",
        Value::Long(_) | Value::Double(_) | Value::NanInteger => "number",
        Value::Date(_) => "date",
        Value::Token(_) => "token",
        Value::Uuid(_) => "uuid",
        Value::Present | Value::Null | Value::Point(..) | Value::Shape(_) => "null",
    }
}
