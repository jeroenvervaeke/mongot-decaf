//! Query templates: the body of a `$search` or `vectorSearch` with `$gen` and `$dataset` values,
//! as `workload-format.md` defines them.

use bson::Bson;
use serde_norway::Value;

/// A value in a query template.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryTemplate {
    Scalar(Bson),
    Document(Vec<(String, QueryTemplate)>),
    Array(Vec<QueryTemplate>),
    /// `{ $gen: ... }`: filled per request.
    Gen(GenSpec),
    /// `{ $dataset: key }`: a property of the dataset.
    Dataset(String),
}

/// The generators of `workload-format.md`.
#[derive(Debug, Clone, PartialEq)]
pub enum GenSpec {
    /// A pool term weighted by document frequency.
    Term,
    /// A term from the lowest 10% of the pool by document frequency.
    RareTerm,
    /// A pool term whose hit count is between `lo` and `hi`.
    TermHits { lo: u64, hi: u64 },
    /// `words` consecutive words of a random document.
    Phrase { words: usize },
    /// The first `len` characters of a sampled term.
    Prefix { len: usize },
    /// A value between two quantiles of a numeric field.
    Number { field: String, quantiles: Quantiles },
    /// A date between two quantiles of a date field.
    Date { field: String, quantiles: Quantiles },
    /// The next vector of the dataset's held-out query set.
    Vector,
    /// One of the listed values.
    Choice(Vec<Bson>),
    /// The token of page `page` of a stored pagination walk.
    SearchAfter { page: usize },
}

/// Two quantiles, `0 <= lo <= hi <= 1`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quantiles {
    lo: f64,
    hi: f64,
}

/// A query template that does not follow the format.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum TemplateError {
    #[error("unknown generator {0}")]
    UnknownGenerator(String),
    #[error("generator {0}: {1}")]
    BadGenerator(&'static str, String),
    #[error("$dataset takes a key name, not {0}")]
    BadDatasetKey(String),
    #[error("map keys must be strings, not {0}")]
    KeyNotString(String),
    #[error("{0} is not a BSON value")]
    NotBson(String),
    #[error("quantiles must satisfy 0 <= lo <= hi <= 1, not [{0}, {1}]")]
    Quantiles(f64, f64),
}

impl Quantiles {
    pub fn new(lo: f64, hi: f64) -> Result<Self, TemplateError> {
        if (0.0..=1.0).contains(&lo) && (0.0..=1.0).contains(&hi) && lo <= hi {
            Ok(Self { lo, hi })
        } else {
            Err(TemplateError::Quantiles(lo, hi))
        }
    }

    pub fn lo(self) -> f64 {
        self.lo
    }

    pub fn hi(self) -> f64 {
        self.hi
    }
}

impl QueryTemplate {
    pub fn parse(value: &Value) -> Result<Self, TemplateError> {
        match value {
            Value::Mapping(map) => {
                if map.len() == 1
                    && let Some((Value::String(key), inner)) = map.iter().next()
                {
                    match key.as_str() {
                        "$gen" => return GenSpec::parse(inner).map(Self::Gen),
                        "$dataset" => {
                            return inner
                                .as_str()
                                .map(|k| Self::Dataset(k.to_owned()))
                                .ok_or_else(|| TemplateError::BadDatasetKey(show(inner)));
                        }
                        _ => {}
                    }
                }
                let mut entries = Vec::with_capacity(map.len());
                for (key, inner) in map {
                    let key = key
                        .as_str()
                        .ok_or_else(|| TemplateError::KeyNotString(show(key)))?;
                    entries.push((key.to_owned(), Self::parse(inner)?));
                }
                Ok(Self::Document(entries))
            }
            Value::Sequence(items) => items
                .iter()
                .map(Self::parse)
                .collect::<Result<_, _>>()
                .map(Self::Array),
            Value::Tagged(tagged) => Self::parse(&tagged.value),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
                scalar(value).map(Self::Scalar)
            }
        }
    }

    /// The value of a top-level key of a document template.
    pub fn get(&self, key: &str) -> Option<&QueryTemplate> {
        match self {
            Self::Document(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            Self::Scalar(_) | Self::Array(_) | Self::Gen(_) | Self::Dataset(_) => None,
        }
    }

    /// Whether the template has a generator anywhere.
    pub fn has_gen(&self, wanted: &dyn Fn(&GenSpec) -> bool) -> bool {
        match self {
            Self::Gen(spec) => wanted(spec),
            Self::Document(entries) => entries.iter().any(|(_, t)| t.has_gen(wanted)),
            Self::Array(items) => items.iter().any(|t| t.has_gen(wanted)),
            Self::Scalar(_) | Self::Dataset(_) => false,
        }
    }
}

impl GenSpec {
    fn parse(value: &Value) -> Result<Self, TemplateError> {
        if let Some(name) = value.as_str() {
            return match name {
                "term" => Ok(Self::Term),
                other => Err(TemplateError::UnknownGenerator(other.to_owned())),
            };
        }
        let Some((Value::String(name), args)) = value
            .as_mapping()
            .filter(|m| m.len() == 1)
            .and_then(|m| m.iter().next())
        else {
            return Err(TemplateError::UnknownGenerator(show(value)));
        };
        match name.as_str() {
            "term" => term(args),
            "phrase" => Ok(Self::Phrase {
                words: usize_arg("phrase", args, "words")?,
            }),
            "prefix" => Ok(Self::Prefix {
                len: usize_arg("prefix", args, "len")?,
            }),
            "number" => {
                let (field, quantiles) = quantile_args("number", args)?;
                Ok(Self::Number { field, quantiles })
            }
            "date" => {
                let (field, quantiles) = quantile_args("date", args)?;
                Ok(Self::Date { field, quantiles })
            }
            "vector" => match args.get("set").and_then(Value::as_str) {
                Some("queries") => Ok(Self::Vector),
                _ => Err(TemplateError::BadGenerator(
                    "vector",
                    "set must be queries".into(),
                )),
            },
            "choice" => args
                .as_sequence()
                .ok_or_else(|| TemplateError::BadGenerator("choice", "needs a list".into()))?
                .iter()
                .map(scalar)
                .collect::<Result<_, _>>()
                .map(Self::Choice),
            "searchAfter" => Ok(Self::SearchAfter {
                page: usize_arg("searchAfter", args, "page")?,
            }),
            other => Err(TemplateError::UnknownGenerator(other.to_owned())),
        }
    }
}

fn term(args: &Value) -> Result<GenSpec, TemplateError> {
    if args.get("rare").and_then(Value::as_bool) == Some(true) {
        return Ok(GenSpec::RareTerm);
    }
    let hits = args
        .get("hits")
        .and_then(Value::as_sequence)
        .ok_or_else(|| TemplateError::BadGenerator("term", "needs rare or hits".into()))?;
    match hits.as_slice() {
        [lo, hi] => match (lo.as_u64(), hi.as_u64()) {
            (Some(lo), Some(hi)) if lo <= hi => Ok(GenSpec::TermHits { lo, hi }),
            _ => Err(TemplateError::BadGenerator(
                "term",
                "hits must be [lo, hi]".into(),
            )),
        },
        _ => Err(TemplateError::BadGenerator(
            "term",
            "hits must be [lo, hi]".into(),
        )),
    }
}

fn usize_arg(generator: &'static str, args: &Value, key: &str) -> Result<usize, TemplateError> {
    args.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| TemplateError::BadGenerator(generator, format!("{key} must be positive")))
}

fn quantile_args(
    generator: &'static str,
    args: &Value,
) -> Result<(String, Quantiles), TemplateError> {
    let field = args
        .get("field")
        .and_then(Value::as_str)
        .ok_or_else(|| TemplateError::BadGenerator(generator, "needs field".into()))?;
    let bounds = args
        .get("quantile")
        .and_then(Value::as_sequence)
        .map(|q| q.iter().map(Value::as_f64).collect::<Option<Vec<_>>>());
    match bounds {
        Some(Some(q)) => match q.as_slice() {
            [lo, hi] => Ok((field.to_owned(), Quantiles::new(*lo, *hi)?)),
            _ => Err(TemplateError::BadGenerator(
                generator,
                "quantile must be [lo, hi]".into(),
            )),
        },
        _ => Err(TemplateError::BadGenerator(
            generator,
            "quantile must be [lo, hi]".into(),
        )),
    }
}

fn scalar(value: &Value) -> Result<Bson, TemplateError> {
    match value {
        Value::Null => Ok(Bson::Null),
        Value::Bool(b) => Ok(Bson::Boolean(*b)),
        Value::String(s) => Ok(Bson::String(s.clone())),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i32::try_from(i).map_or(Bson::Int64(i), Bson::Int32))
            } else {
                n.as_f64()
                    .map(Bson::Double)
                    .ok_or_else(|| TemplateError::NotBson(n.to_string()))
            }
        }
        Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => {
            Err(TemplateError::NotBson(show(value)))
        }
    }
}

fn show(value: &Value) -> String {
    serde_norway::to_string(value)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn gen_of(yaml: &str) -> Result<GenSpec, TemplateError> {
        let value: Value = serde_norway::from_str(yaml).unwrap();
        match QueryTemplate::parse(&value)? {
            QueryTemplate::Gen(spec) => Ok(spec),
            other => panic!("not a generator: {other:?}"),
        }
    }

    #[rstest]
    #[case("{ $gen: term }", GenSpec::Term)]
    #[case("{ $gen: { term: { rare: true } } }", GenSpec::RareTerm)]
    #[case("{ $gen: { term: { hits: [1000, 10000] } } }", GenSpec::TermHits { lo: 1000, hi: 10000 })]
    #[case("{ $gen: { phrase: { words: 3 } } }", GenSpec::Phrase { words: 3 })]
    #[case("{ $gen: { prefix: { len: 4 } } }", GenSpec::Prefix { len: 4 })]
    #[case("{ $gen: { number: { field: year, quantile: [0.2, 0.5] } } }", GenSpec::Number { field: "year".into(), quantiles: Quantiles { lo: 0.2, hi: 0.5 } })]
    #[case("{ $gen: { date: { field: published, quantile: [0.9, 1.0] } } }", GenSpec::Date { field: "published".into(), quantiles: Quantiles { lo: 0.9, hi: 1.0 } })]
    #[case("{ $gen: { vector: { set: queries } } }", GenSpec::Vector)]
    #[case("{ $gen: { choice: [c01, c02] } }", GenSpec::Choice(vec![Bson::String("c01".into()), Bson::String("c02".into())]))]
    #[case("{ $gen: { searchAfter: { page: 10 } } }", GenSpec::SearchAfter { page: 10 })]
    fn parses_every_generator(#[case] yaml: &str, #[case] expected: GenSpec) {
        assert_eq!(gen_of(yaml).unwrap(), expected);
    }

    #[rstest]
    #[case("{ $gen: words }")]
    #[case("{ $gen: { phrase: { words: 0 } } }")]
    #[case("{ $gen: { term: { hits: [10, 1] } } }")]
    #[case("{ $gen: { number: { field: year, quantile: [0.6, 0.5] } } }")]
    #[case("{ $gen: { vector: { set: other } } }")]
    fn rejects_bad_generators(#[case] yaml: &str) {
        assert!(gen_of(yaml).is_err());
    }

    #[test]
    fn keeps_document_order_and_dataset_keys() {
        let value: Value =
            serde_norway::from_str("{ path: { $dataset: vectorField }, limit: 10 }").unwrap();
        assert_eq!(
            QueryTemplate::parse(&value).unwrap(),
            QueryTemplate::Document(vec![
                ("path".into(), QueryTemplate::Dataset("vectorField".into())),
                ("limit".into(), QueryTemplate::Scalar(Bson::Int32(10))),
            ])
        );
    }
}
