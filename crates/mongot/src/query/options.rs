//! The option types operators share: paths, query strings, scores, fuzzy matching.

use std::fmt;

use std::collections::HashSet;

use regex::Regex;
use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Deserializer, MapAccess, Visitor};

pub use crate::definition::NonEmpty;
use crate::definition::rule;
use crate::engine::{Engine, Expression, FieldName, Label, MultiTerm, Query};

rule!(
    /// A path pattern in which each `*` stands for any characters.
    Wildcard(String = "String"), text => match (text.contains('*'), text.contains("**")) {
        (false, _) => Some("must contain a \"*\""),
        (_, true) => Some("cannot contain more than 1 \"*\" next to each other"),
        _ => None,
    }
);
rule!(
    /// The name of a `multi` variant of a field.
    Multi(String = "String"), text => text.contains('.').then_some("cannot contain \".\"")
);
rule!(
    /// A number above zero.
    Positive(f64 = "f64"), number => (*number <= 0.0).then_some("must be positive")
);
rule!(
    /// A number that is zero or more.
    NonNegative(f64 = "f64"), number => (*number < 0.0).then_some("cannot be negative")
);
rule!(
    /// The factor of a boost.
    BoostValue(f32 = "f32"), number => (*number <= 0.0).then_some("must be positive")
);
rule!(
    /// The score of every match of an operator with a constant score.
    ConstantValue(f32 = "f32"), number => (*number < 0.0).then_some("cannot be negative")
);
rule!(
    /// The largest edit distance of a fuzzy match.
    MaxEdits(i32 = "i32"), edits => (!(1..=2).contains(edits)).then_some("must be either 1 or 2")
);

/// A value whose fields agree with each other.
#[derive(Debug, Clone)]
pub struct Valid<T>(pub T);

/// A rule between the fields of a type.
pub trait Rule {
    /// What is wrong with the value, if anything.
    fn problem(&self) -> Option<&'static str>;
}

impl<'de, T: Deserialize<'de> + Rule> Deserialize<'de> for Valid<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = T::deserialize(deserializer)?;
        value.problem().map_or(Ok(Self(value)), |problem| Err(de::Error::custom(problem)))
    }
}

/// An integer from `MIN` to `MAX`. Without an upper limit, `MIN` is 1.
#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(try_from = "i32")]
pub struct Bounded<const MIN: i32, const MAX: i32>(pub u32);

impl<const MIN: i32, const MAX: i32> TryFrom<i32> for Bounded<MIN, MAX> {
    type Error = String;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        let within = u32::try_from(value).ok().filter(|_| (MIN..=MAX).contains(&value));
        let problem = if MAX == i32::MAX { "must be positive".to_owned() } else { format!("must be within bounds [{MIN}..{MAX}]") };
        within.map(Self).ok_or(problem)
    }
}

/// The `path` of an operator: a field, one of its `multi` variants, or a wildcard over fields.
#[derive(Debug, Clone, PartialEq)]
pub enum Path {
    Field(FieldName),
    Wildcard(Wildcard),
}

#[derive(Deserialize)]
struct PathDocument {
    wildcard: Option<Wildcard>,
    multi: Option<Multi>,
    value: Option<String>,
}

impl<'de> Deserialize<'de> for Path {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PathVisitor;
        impl<'de> Visitor<'de> for PathVisitor {
            type Value = Path;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a document or string")
            }

            fn visit_str<E: de::Error>(self, path: &str) -> Result<Path, E> {
                Ok(Path::Field(FieldName::path(path)))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Path, A::Error> {
                let document = PathDocument::deserialize(MapAccessDeserializer::new(map))?;
                let multi = document.multi.map(|Multi(multi)| multi);
                match (document.wildcard, multi, document.value) {
                    (Some(_), Some(_), _) => Err(de::Error::custom("multi cannot be defined along with wildcard")),
                    (Some(wildcard), None, _) => Ok(Path::Wildcard(wildcard)),
                    (None, _, None) => Err(de::Error::missing_field("value")),
                    (None, multi, Some(path)) => Ok(Path::Field(FieldName { path: path.into(), multi })),
                }
            }
        }
        deserializer.deserialize_any(PathVisitor)
    }
}

impl Path {
    /// The fields the paths name in `index`, each once: a wildcard stands for the paths it matches of the
    /// documents embedded at `root`, or of the root documents.
    pub fn resolve(paths: &[Path], index: &Engine, root: Option<&str>) -> Vec<FieldName> {
        let mut fields = Vec::new();
        for path in paths {
            match path {
                Path::Field(field) => fields.push(field.clone()),
                Path::Wildcard(Wildcard(pattern)) => {
                    let literals: Vec<String> = pattern.split('*').map(regex::escape).collect();
                    let pattern = Regex::new(&format!("^{}$", literals.join(".*")));
                    let matches = |path: &&str| pattern.as_ref().is_ok_and(|p| p.is_match(path)) && index.embedded_root(path) == root;
                    fields.extend(index.term_paths().into_iter().filter(matches).map(FieldName::path));
                }
            }
        }
        let mut known = HashSet::new();
        fields.retain(|field| known.insert(field.clone()));
        fields
    }
}

/// The `score` option: how the score of an operator's matches is changed.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename = "$bsonx::Closed", rename_all = "camelCase")]
pub enum Score {
    Boost(Valid<Boost>),
    Constant { value: ConstantValue },
    Function(Expression),
}

/// A boost by a `value`, or by the number at a `path`, with a default for documents without one.
#[derive(Debug, Clone, Deserialize)]
pub struct Boost {
    value: Option<BoostValue>,
    path: Option<String>,
    undefined: Option<f64>,
}

impl Boost {
    /// The path the boost reads, if it does.
    pub fn path(&self) -> Vec<&str> {
        self.path.as_deref().into_iter().collect()
    }
}

impl Rule for Boost {
    fn problem(&self) -> Option<&'static str> {
        match (&self.value, &self.path, self.undefined) {
            (None, None, _) => Some("one of [value, path] must be present"),
            (Some(_), Some(_), _) => Some("only one of [value, path] may be present"),
            (Some(_), None, Some(_)) => Some("\"undefined\" cannot be present when \"value\" is present"),
            _ => None,
        }
    }
}

impl Score {
    /// The paths the score reads numbers from (`Score.getChildPaths`).
    pub fn paths(&self) -> Vec<&str> {
        match self {
            Self::Boost(Valid(boost)) => boost.path(),
            Self::Function(expression) => expression.paths(),
            Self::Constant { .. } => Vec::new(),
        }
    }

    /// `query` with a score option applied (`LuceneQueryScorer.scoreQuery`).
    pub fn apply(score: Option<&Self>, index: &Engine, query: Query) -> Result<Query, String> {
        let expression = match score {
            None => return Ok(query),
            Some(Self::Constant { value }) => return Ok(query.constant().boosted(value.0)),
            Some(Self::Boost(Valid(Boost { value: Some(value), .. }))) => return Ok(query.boosted(value.0)),
            Some(Self::Boost(Valid(boost))) => Expression::boost(boost.path.clone().unwrap_or_default(), boost.undefined.unwrap_or(0.0)),
            Some(Self::Function(expression)) => expression.clone(),
        };
        match expression.paths().into_iter().find(|path| !index.is_number(path)) {
            Some(path) => Err(format!("path expression for function score requires path \"{path}\" to be indexed as numeric")),
            None => Ok(Query::Function(Box::new(query), expression)),
        }
    }
}

/// A fraction from 0 to 1.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(try_from = "f32")]
pub struct Fraction(pub f32);

impl TryFrom<f32> for Fraction {
    type Error = &'static str;

    fn try_from(value: f32) -> Result<Self, Self::Error> {
        (0.0..=1.0).contains(&value).then_some(Self(value)).ok_or("must be within bounds [0.0..1.0]")
    }
}

/// The `fuzzy` option: match terms within an edit distance of the query terms.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Fuzzy {
    pub(super) max_edits: Option<MaxEdits>,
    pub(super) prefix_length: Option<u32>,
    max_expansions: Option<Bounded<1, 1000>>,
}

impl Fuzzy {
    /// The `FuzzyQuery` of one analyzed term.
    pub fn query(&self, index: &Engine, field: &FieldName, term: &str) -> Query {
        let edits = self.max_edits.as_ref().map_or(2, |edits| edits.0.unsigned_abs());
        let prefix = self.prefix_length.unwrap_or(0);
        let expansions = self.max_expansions.map_or(50, |expansions| expansions.0);
        let label = Label::Pattern(MultiTerm::Fuzzy(edits, prefix), field.clone(), term.to_owned());
        crate::engine::fuzzy_query(index, field, term, edits, prefix, expansions).labeled(label)
    }
}
