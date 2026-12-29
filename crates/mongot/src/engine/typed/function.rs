//! Function scores: an expression over the score of a match and the numbers of its document
//! (`query/scores/expressions`, `lucene/query/values`).

use std::fmt;

use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Deserializer, MapAccess, Visitor};

use crate::java;

/// An expression that gives the score of a matched document.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename = "$bsonx::Closed", rename_all = "camelCase")]
pub enum Expression {
    Add(Arguments<true>),
    /// The score times a number (`FunctionScoreQuery.boostByValue`).
    #[serde(skip)]
    Boost(Number),
    Constant(f64),
    Gauss(Gauss),
    Log(Box<Expression>),
    Log1p(Box<Expression>),
    Multiply(Arguments<false>),
    /// `near` on doubles: 1 at an origin and a half at a distance of the pivot from it.
    #[serde(skip)]
    Near(Box<Near>),
    Path(Number),
    Score(Relevance),
}

/// What a distance is measured from (`NumericNearQueryFactory`).
#[derive(Debug, Clone, PartialEq)]
pub struct Near {
    /// The Lucene field of the path.
    pub field: String,
    pub path: String,
    pub origin: f64,
    pub pivot: f64,
}

/// `NumericNearQueryFactory.SCORING_EXPR`.
pub const NEAR: &str = "pivot / (pivot + abs(origin - value))";

/// The two or more arguments of an `add` or a `multiply`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "Vec<Expression>")]
pub struct Arguments<const ADD: bool>(Vec<Expression>);

impl<const ADD: bool> TryFrom<Vec<Expression>> for Arguments<ADD> {
    type Error = String;

    fn try_from(arguments: Vec<Expression>) -> Result<Self, Self::Error> {
        let name = if ADD { "add" } else { "multiply" };
        if arguments.len() < 2 { Err(format!("{name} expression must have at least two arguments")) } else { Ok(Self(arguments)) }
    }
}

/// The single number of the document at a path, or `undefined` for a document without one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct NumberAt {
    value: String,
    #[serde(default)]
    undefined: f64,
}

/// A [`NumberAt`] given as a document, or as only its path.
#[derive(Debug, Clone, PartialEq)]
pub struct Number(NumberAt);

impl<'de> Deserialize<'de> for Number {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NumberVisitor;
        impl<'de> Visitor<'de> for NumberVisitor {
            type Value = Number;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a document or string")
            }

            fn visit_str<E: de::Error>(self, path: &str) -> Result<Number, E> {
                Ok(Number(NumberAt { value: path.to_owned(), undefined: 0.0 }))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Number, A::Error> {
                NumberAt::deserialize(MapAccessDeserializer::new(map)).map(Number)
            }
        }
        deserializer.deserialize_any(NumberVisitor)
    }
}

/// The relevance score of the match: the string `relevance`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub struct Relevance;

impl TryFrom<String> for Relevance {
    type Error = &'static str;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        if name == "relevance" { Ok(Self) } else { Err("score field must have value \"relevance\"") }
    }
}

/// A decay from 1 at `origin`, to `decay` at a distance of `scale` past `offset`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Gauss {
    path: Number,
    origin: f64,
    #[serde(deserialize_with = "nonzero")]
    scale: f64,
    #[serde(default)]
    offset: f64,
    #[serde(default = "half", deserialize_with = "fraction")]
    decay: f64,
}

fn half() -> f64 {
    0.5
}

fn nonzero<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    checked(deserializer, |scale| scale != 0.0, "must be nonzero")
}

fn fraction<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    checked(deserializer, |decay| decay > 0.0 && decay < 1.0, "must be between 0 and 1 (exclusive)")
}

fn checked<'de, D: Deserializer<'de>>(deserializer: D, valid: fn(f64) -> bool, problem: &str) -> Result<f64, D::Error> {
    f64::deserialize(deserializer).and_then(|number| if valid(number) { Ok(number) } else { Err(de::Error::custom(problem)) })
}

impl Expression {
    /// The score times the number at a path.
    pub fn boost(path: String, undefined: f64) -> Self {
        Self::Boost(Number(NumberAt { value: path, undefined }))
    }

    /// The paths whose numbers the expression reads.
    pub fn paths(&self) -> Vec<&str> {
        match self {
            Self::Add(Arguments(arguments)) | Self::Multiply(Arguments(arguments)) => arguments.iter().flat_map(Self::paths).collect(),
            Self::Log(argument) | Self::Log1p(argument) => argument.paths(),
            Self::Boost(Number(number)) | Self::Path(Number(number)) | Self::Gauss(Gauss { path: Number(number), .. }) => {
                vec![&number.value]
            }
            Self::Near(near) => vec![&near.path],
            Self::Constant(_) | Self::Score(_) => Vec::new(),
        }
    }

    /// Whether the value depends on the score of the match.
    pub fn uses_score(&self) -> bool {
        match self {
            Self::Score(_) | Self::Boost(_) => true,
            Self::Add(Arguments(arguments)) | Self::Multiply(Arguments(arguments)) => arguments.iter().any(Self::uses_score),
            Self::Log(argument) | Self::Log1p(argument) => argument.uses_score(),
            Self::Constant(_) | Self::Path(_) | Self::Gauss(_) | Self::Near(_) => false,
        }
    }

    /// The value for a match with `score`, in a document whose single number at a path is
    /// `number(path)`.
    pub fn value(&self, score: f64, number: &impl Fn(&str) -> Option<f64>) -> f64 {
        let at = |Number(at): &Number| number(&at.value).unwrap_or(at.undefined);
        match self {
            Self::Add(Arguments(arguments)) => arguments.iter().map(|argument| argument.value(score, number)).sum(),
            Self::Multiply(Arguments(arguments)) => arguments.iter().map(|argument| argument.value(score, number)).product(),
            Self::Constant(constant) => *constant,
            Self::Boost(number) => score * at(number),
            Self::Log(argument) => argument.value(score, number).log10(),
            Self::Log1p(argument) => (1.0 + argument.value(score, number)).log10(),
            Self::Near(near) => near.pivot / (near.pivot + (near.origin - number(&near.path).unwrap_or_default()).abs()),
            Self::Path(path) => at(path),
            Self::Score(Relevance) => score,
            Self::Gauss(gauss) => {
                let distance = (at(&gauss.path) - gauss.origin).abs() - gauss.offset;
                // Unlike `max` this keeps a NaN, as Java does.
                let distance = if distance < 0.0 { 0.0 } else { distance };
                (distance.powi(2) / (gauss.scale.powi(2) / gauss.decay.ln())).exp()
            }
        }
    }
}

/// `DoubleValuesSource.toString`.
impl fmt::Display for Expression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let joined = |arguments: &[Self], operator: &str| arguments.iter().map(Self::to_string).collect::<Vec<_>>().join(operator);
        match self {
            Self::Add(Arguments(arguments)) => write!(f, "({})", joined(arguments, " + ")),
            Self::Multiply(Arguments(arguments)) => write!(f, "({})", joined(arguments, " * ")),
            Self::Boost(Number(number)) => write!(f, "boost({})", number.value),
            Self::Constant(constant) => write!(f, "constant({})", java::number(*constant)),
            Self::Log(argument) => write!(f, "log({argument})"),
            Self::Log1p(argument) => write!(f, "log1p({argument})"),
            Self::Near(_) => write!(f, "expr({NEAR})"),
            Self::Path(Number(number)) => f.write_str(&number.value),
            Self::Score(Relevance) => f.write_str("scores"),
            Self::Gauss(Gauss { path: Number(path), origin, scale, offset, decay }) => {
                let [origin, scale, offset, decay] = [origin, scale, offset, decay].map(|number| java::number(*number));
                write!(f, "exp((max(0, |{} - {origin}| - {offset})^2) / 2 * ({scale}^2 / 2 * ln({decay})))", path.value)
            }
        }
    }
}
