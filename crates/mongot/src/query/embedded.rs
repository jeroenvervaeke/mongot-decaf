//! Operators on documents embedded in arrays: `embeddedDocument`, `hasAncestor`, `hasRoot`, and
//! `exists` (`EmbeddedDocumentQueryFactory`, `HasAncestorQueryFactory`, `HasRootQueryFactory`,
//! `ExistsQueryFactory`).

use std::collections::BTreeMap;

use serde::Deserialize;

use super::options::{Boost, ConstantValue, NonEmpty, Score, Valid};
use super::{Join, Nested, Operator, Paths, in_scope, is_child};
use crate::engine::{Aggregate, DocId, Engine, Expression, Occur, Query};

/// Documents with a matching element in the array at `path`. The elements are scored and their
/// scores combined.
#[derive(Debug)]
pub struct EmbeddedDocument {
    path: String,
    operator: Box<Nested>,
    score: Option<EmbeddedScore>,
}

#[derive(Deserialize)]
struct EmbeddedDocumentOptions {
    path: NonEmpty,
    operator: Box<Nested>,
    score: Option<EmbeddedScore>,
}

/// The embedded documents a facet or a sort key reads its values from, in place of the root
/// document: those at `path` that an operator matches (`EmbeddedDocumentScope`).
#[derive(Debug)]
pub struct Scope {
    pub path: String,
    operator: Nested,
}

#[derive(Deserialize)]
struct ScopeOptions {
    path: NonEmpty,
    operator: Nested,
}

impl<'de> Deserialize<'de> for Scope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let ScopeOptions { path: NonEmpty(path), operator } = Deserialize::deserialize(deserializer)?;
        below(&path, &operator)?;
        Ok(Self { path, operator })
    }
}

/// Fails when an operator on the documents embedded at `path` reads another path.
fn below<E: serde::de::Error>(path: &str, operator: &Nested) -> Result<(), E> {
    // An operator that cannot say which paths it reads is rejected when the query is checked.
    let outside = operator.paths().unwrap_or_default().all().find(|child| !is_child(child, path));
    outside.map_or(Ok(()), |child| Err(E::custom(format!("{child} is not a subfield of {path}"))))
}

impl Scope {
    /// Checks that the operator fits the embedded documents it is evaluated on.
    pub fn validate(&self) -> Result<(), String> {
        self.operator.fits(super::Scope { joins: 0, root: Some((&self.path, "embeddedDocument.path")) })
    }

    /// The query that finds the embedded documents.
    pub fn query(&self, index: &Engine) -> Result<Query, String> {
        in_scope(Some(&self.path), || self.operator.query(index))
    }

    /// The matching embedded documents per root document, both in document order.
    pub fn children(&self, index: &Engine) -> Result<BTreeMap<DocId, Vec<DocId>>, String> {
        let mut children: BTreeMap<DocId, Vec<DocId>> = BTreeMap::new();
        for (child, _) in self.query(index)?.run_in(index, Some(&self.path)) {
            children.entry(index.root_of(child)).or_default().push(child);
        }
        Ok(children)
    }
}

impl<'de> Deserialize<'de> for EmbeddedDocument {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let EmbeddedDocumentOptions { path: NonEmpty(path), operator, score } = Deserialize::deserialize(deserializer)?;
        below(&path, &operator)?;
        Ok(Self { path, operator, score })
    }
}

/// The score options of `embeddedDocument`: those of every operator, and `embedded`.
#[derive(Debug, Deserialize)]
#[serde(rename = "$bsonx::OneKey", rename_all = "camelCase")]
enum EmbeddedScore {
    Boost(Valid<Boost>),
    Constant {
        value: ConstantValue,
    },
    Function(Expression),
    /// How the scores of the matching elements combine, and what happens to the result.
    #[serde(rename_all = "camelCase")]
    Embedded {
        #[serde(default)]
        aggregate: Aggregate,
        outer_score: Option<Score>,
    },
}

impl Operator for EmbeddedDocument {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        if !index.is_embedded(&self.path) {
            return Err(format!("embeddedDocument requires path '{}' to be indexed as 'embeddedDocuments'", self.path));
        }
        let (aggregate, outer) = match &self.score {
            Some(EmbeddedScore::Embedded { aggregate, outer_score }) => (*aggregate, outer_score.as_ref()),
            Some(EmbeddedScore::Boost(boost)) => (Aggregate::Sum, Some(&Score::Boost(boost.clone()))),
            Some(EmbeddedScore::Constant { value }) => (Aggregate::Sum, Some(&Score::Constant { value: value.clone() })),
            Some(EmbeddedScore::Function(function)) => (Aggregate::Sum, Some(&Score::Function(function.clone()))),
            None => (Aggregate::Sum, None),
        };
        let elements = Box::new(in_scope(Some(&self.path), || self.operator.query(index))?);
        Score::apply(outer, index, Query::Embedded(self.path.clone(), elements, aggregate))
    }

    fn paths(&self) -> Result<Paths, String> {
        let score = match &self.score {
            Some(EmbeddedScore::Boost(Valid(boost))) => boost.path(),
            Some(EmbeddedScore::Function(expression)) => expression.paths(),
            Some(EmbeddedScore::Embedded { outer_score, .. }) => outer_score.as_ref().map(Score::paths).unwrap_or_default(),
            Some(EmbeddedScore::Constant { .. }) | None => Vec::new(),
        };
        Ok(Paths { own: vec![self.path.clone()], score: score.into_iter().map(str::to_owned).collect() })
    }

    fn children(&self) -> Vec<&Nested> {
        vec![&self.operator]
    }

    fn join(&self) -> Option<Join<'_>> {
        Some(Join::Embedded(&self.path))
    }
}

/// Embedded documents whose ancestor at `ancestorPath` matches.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HasAncestor {
    ancestor_path: String,
    operator: Box<Nested>,
    score: Option<Score>,
}

impl Operator for HasAncestor {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let matching = in_scope(Some(&self.ancestor_path), || self.operator.query(index))?;
        let ancestors = Query::Descendants(Some(self.ancestor_path.clone()), Box::new(matching));
        Score::apply(self.score.as_ref(), index, with_child_filter(ancestors))
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(Paths::new([], self.score.as_ref()))
    }

    fn children(&self) -> Vec<&Nested> {
        vec![&self.operator]
    }

    fn join(&self) -> Option<Join<'_>> {
        Some(Join::Ancestor(&self.ancestor_path))
    }
}

/// The reference requires both the join and a filter on the embedded documents; the filter is a
/// term query that adds 1 to every score.
fn with_child_filter(join: Query) -> Query {
    Query::Boolean(vec![(Occur::Must, join), (Occur::Must, Query::MatchAll)])
}

/// Embedded documents whose root document matches.
#[derive(Debug, Deserialize)]
pub struct HasRoot {
    operator: Box<Nested>,
    score: Option<Score>,
}

impl Operator for HasRoot {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let roots = Query::Descendants(None, Box::new(in_scope(None, || self.operator.query(index))?));
        Score::apply(self.score.as_ref(), index, with_child_filter(roots))
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(Paths::new([], self.score.as_ref()))
    }

    fn children(&self) -> Vec<&Nested> {
        vec![&self.operator]
    }

    fn join(&self) -> Option<Join<'_>> {
        Some(Join::Root)
    }
}
