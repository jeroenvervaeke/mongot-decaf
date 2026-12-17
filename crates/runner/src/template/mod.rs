//! Scenario values: BSON with `$$` operators inside, parsed from YAML.

mod merge;
mod parse;

use bson::Bson;
use fancy_regex::Regex;

pub use merge::{MergeError, apply_merge_keys};
pub use parse::ParseError;

/// A value written in a scenario. Plain values are BSON; `$$` operators can appear anywhere.
#[derive(Debug, Clone)]
pub enum Template {
    /// A scalar BSON value, matched by type and value.
    Scalar(Bson),
    /// A document whose keys keep their order, matched strictly.
    Document(Vec<(String, Template)>),
    /// An array, matched element by element.
    Array(Vec<Template>),
    /// A `$$` operator.
    Op(Box<Operator>),
}

/// The `$$` operators of the scenario format.
#[derive(Debug, Clone)]
pub enum Operator {
    Any,
    Absent,
    Type(BsonType),
    Compare(Comparison, Template),
    /// Several comparisons in one mapping, which must all hold.
    AllOf(Vec<Operator>),
    Contains(String),
    Regex(Regex),
    Len(Template),
    Unordered(Vec<Template>),
    /// The value matches at least one of these templates.
    OneOf(Vec<Template>),
    Partial(Vec<(String, Template)>),
    /// Inside an array: the remaining elements are not checked.
    Rest,
    Ref(String),
    Golden(Option<Tolerance>),
    Repeat {
        string: String,
        times: usize,
    },
    Fill {
        ch: char,
        bytes: usize,
    },
}

/// The comparison operators `$$eq` to `$$lte`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
}

/// How far a golden double may be from the recorded one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tolerance {
    pub ulps: u64,
}

/// The BSON type names that `$$type` accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BsonType {
    Int,
    Long,
    Double,
    String,
    Object,
    Array,
    BinData,
    Bool,
    Null,
    Date,
    Timestamp,
    ObjectId,
    MinKey,
    MaxKey,
    Decimal,
    Regex,
}

impl BsonType {
    /// The type of a BSON value, or `None` for types the format has no name for.
    pub fn of(value: &Bson) -> Option<Self> {
        Some(match value {
            Bson::Int32(_) => Self::Int,
            Bson::Int64(_) => Self::Long,
            Bson::Double(_) => Self::Double,
            Bson::String(_) => Self::String,
            Bson::Document(_) => Self::Object,
            Bson::Array(_) => Self::Array,
            Bson::Binary(_) => Self::BinData,
            Bson::Boolean(_) => Self::Bool,
            Bson::Null => Self::Null,
            Bson::DateTime(_) => Self::Date,
            Bson::Timestamp(_) => Self::Timestamp,
            Bson::ObjectId(_) => Self::ObjectId,
            Bson::MinKey => Self::MinKey,
            Bson::MaxKey => Self::MaxKey,
            Bson::Decimal128(_) => Self::Decimal,
            Bson::RegularExpression(_) => Self::Regex,
            Bson::JavaScriptCode(_)
            | Bson::JavaScriptCodeWithScope(_)
            | Bson::Symbol(_)
            | Bson::Undefined
            | Bson::DbPointer(_) => return None,
        })
    }

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "int" => Self::Int,
            "long" => Self::Long,
            "double" => Self::Double,
            "string" => Self::String,
            "object" => Self::Object,
            "array" => Self::Array,
            "binData" => Self::BinData,
            "bool" => Self::Bool,
            "null" => Self::Null,
            "date" => Self::Date,
            "timestamp" => Self::Timestamp,
            "objectId" => Self::ObjectId,
            "minKey" => Self::MinKey,
            "maxKey" => Self::MaxKey,
            "decimal" => Self::Decimal,
            "regex" => Self::Regex,
            _ => return None,
        })
    }
}

impl Template {
    /// Parses a YAML value. Merge keys must already be applied.
    pub fn from_yaml(value: &serde_norway::Value) -> Result<Self, ParseError> {
        parse::parse(value)
    }

    /// The template of a plain BSON value, with no operators.
    pub fn from_bson(value: &Bson) -> Self {
        if let Bson::Document(doc) = value {
            return Self::Document(
                doc.iter()
                    .map(|(k, v)| (k.clone(), Self::from_bson(v)))
                    .collect(),
            );
        }
        if let Bson::Array(items) = value {
            return Self::Array(items.iter().map(Self::from_bson).collect());
        }
        Self::Scalar(value.clone())
    }

    /// The value under `key` if this is a document.
    pub fn get(&self, key: &str) -> Option<&Template> {
        match self {
            Self::Document(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            Self::Scalar(_) | Self::Array(_) | Self::Op(_) => None,
        }
    }

    /// The string if this is a plain string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Scalar(Bson::String(s)) => Some(s),
            Self::Scalar(_) | Self::Document(_) | Self::Array(_) | Self::Op(_) => None,
        }
    }
}

impl<'de> serde::Deserialize<'de> for Template {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_norway::Value::deserialize(deserializer)?;
        Self::from_yaml(&value).map_err(serde::de::Error::custom)
    }
}
