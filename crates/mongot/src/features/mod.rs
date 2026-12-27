//! The query features around an operator: count, sort, pagination and facets. Each feature has
//! its own file; this one holds the query model (`index/query/SearchQuery`) and runs a query.

pub mod aggregate;
mod buckets;
mod execution;
pub mod explain;
pub mod facet;
pub mod highlight;
pub mod lucene;
pub mod merge;
pub mod optimizer;
mod paginate;
mod present;
mod score_details;
pub mod sort;
use crate::engine::stored_source;

use std::sync::LazyLock;

use bson::{Document, doc};
use serde::Deserialize;

use aggregate::{Input, Member};
pub use execution::{Execution, Hit, RowOptions, Summary};
use facet::{Facets, Mode, Operation};

use crate::bsonx::{self, Context, ParseError, Parsed, Raw};
use crate::engine::{Engine, Matches, Query};
use crate::overrides;
use crate::query::options::NonEmpty;
use crate::query::{Operator, in_scope, operator_names, parse_operator};
use paginate::Token;
use present::Presentation;
use sort::{Sort, Version};

/// `Count`: how exactly the matches are counted.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Count {
    #[serde(rename = "type")]
    pub kind: CountKind,
    threshold: u32,
}

impl Default for Count {
    fn default() -> Self {
        Self { kind: CountKind::default(), threshold: 1000 }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CountKind {
    #[default]
    LowerBound,
    Total,
}

impl CountKind {
    pub fn key(self) -> &'static str {
        match self {
            CountKind::LowerBound => "lowerBound",
            CountKind::Total => "total",
        }
    }
}

/// The fields of a query document next to its operator or collector, in the order the
/// reference reads them.
#[derive(Debug, Deserialize)]
#[serde(rename = "allowUnknownFields", rename_all = "camelCase")]
struct Options {
    sort_beta_v1: Option<Raw>,
    sort: Option<Raw>,
    return_scope: Option<ReturnScope>,
    search_before: Option<String>,
    search_after: Option<String>,
    #[serde(default)]
    return_stored_source: bool,
    index: Option<NonEmpty>,
    #[serde(default)]
    count: Count,
    #[serde(rename = "concurrent")]
    _concurrent: Option<bool>,
}

/// Every field a query document may have.
static KNOWN: LazyLock<Vec<&str>> = LazyLock::new(|| [FIELDS, operator_names()].concat());

/// The fields of a query document apart from its operators.
const FIELDS: &[&str] = &[
    "concurrent",
    "count",
    "facet",
    "highlight",
    "index",
    "returnScope",
    "returnStoredSource",
    "scoreDetails",
    "searchAfter",
    "searchBefore",
    "searchNodePreference",
    "sort",
    "sortBetaV1",
    "tracking",
];

/// `returnScope`: return the embedded documents at a path in place of the root documents.
#[derive(Debug, Deserialize)]
struct ReturnScope {
    path: String,
}

#[derive(Debug)]
pub struct SearchQuery {
    pub index: String,
    /// `None` matches every document: a collector without an operator.
    operator: Option<Box<dyn Operator>>,
    pub count: Count,
    pub return_stored_source: bool,
    pub sort: Option<Sort>,
    /// `searchAfter`, or `searchBefore` with the sort reversed.
    after: Option<(Token, paginate::Direction)>,
    pub facets: Option<Facets>,
    return_scope: Option<ReturnScope>,
    presentation: Presentation,
    /// The query document itself.
    source: Document,
}

impl SearchQuery {
    pub fn parse(source: Document) -> Parsed<Self> {
        let (root, query) = (Context::root(), &source);
        // `validateKnnBetaOperator` and `validateVectorSearchOperator`: what the vector operators exclude.
        let has = |keys: &[&str]| keys.iter().any(|key| query.contains_key(*key));
        let excluded = match () {
            () if has(&["knnBeta"]) && has(&["sortBetaV1"]) => "knnBeta is not allowed to be used with the sort option",
            () if !has(&["vectorSearch"]) => "",
            () if has(&["sort", "sortBetaV1"]) => "Sort option is not supported with the 'vectorSearch' operator. Use $sort stage instead.",
            () if has(&["searchAfter", "searchBefore"]) => {
                "Pagination is not supported with the 'vectorSearch' operator. Use $skip and $limit stages instead."
            }
            () if has(&["highlight"]) => "Highlighting is not supported with the 'vectorSearch' operator.",
            () if has(&["tracking"]) => "Term tracking is not supported with the 'vectorSearch' operator.",
            () => "",
        };
        if !excluded.is_empty() {
            return Err(ParseError::plain(excluded));
        }
        let (operator, facets) = match query.get("facet") {
            Some(_) if crate::query::has_operator(query) => {
                return Err(ParseError::plain("Top-level operator is not allowed to be used with collector"));
            }
            Some(collector) => {
                let context = root.child("facet");
                let collector = collector.as_document().ok_or_else(|| context.unexpected_type("document", collector))?;
                (None, Some(Facets::parse(&context, collector)?))
            }
            None => (Some(parse_operator(&root, query)?), None),
        };
        let options: Options = bsonx::from_document(&root, query)?;
        let plain = |problem: &str| Err(ParseError::plain(problem));
        let sort = match (&options.sort_beta_v1, &options.sort) {
            (Some(_), Some(_)) => return plain("at most one of [sortBetaV1, sort] may be present"),
            (Some(Raw(beta)), None) => Some(Sort::parse(&root.child("sortBetaV1"), beta, Version::BetaV1)?),
            (None, Some(Raw(sort))) => Some(Sort::parse(&root.child("sort"), sort, Version::Sort)?),
            (None, None) => None,
        };
        if let Some(path) = sort.as_ref().and_then(Sort::scoped_path) {
            let name = if options.sort.is_some() { "sort" } else { "sortBetaV1" };
            let context = root.child(name).child(path).child("embeddedDocument");
            if !overrides::dynamic_feature_flag("mongot.featureFlag.enableEmbeddedScopedSort").unwrap_or(true) {
                return Err(context.error("is not currently supported on this cluster"));
            } else if options.return_scope.is_some() {
                return Err(context.error("cannot be used with returnScope"));
            }
        }
        let after = match (&options.search_after, &options.search_before) {
            (Some(_), Some(_)) => return plain("at most one of [searchAfter, searchBefore] may be present"),
            (Some(token), None) => Some((Token::parse(&root.child("searchAfter"), token)?, paginate::Direction::After)),
            (None, Some(token)) => Some((Token::parse(&root.child("searchBefore"), token)?, paginate::Direction::Before)),
            (None, None) => None,
        };
        bsonx::reject_unknown(&root, query, &KNOWN)?;
        Ok(Self {
            index: options.index.map_or_else(|| "default".to_owned(), |index| index.0),
            operator,
            count: options.count,
            return_stored_source: options.return_stored_source,
            sort,
            after,
            facets,
            return_scope: options.return_scope,
            presentation: bsonx::from_document(&root, query)?,
            source,
        })
    }

    /// The query document itself.
    pub fn source(&self) -> &Document {
        &self.source
    }
}

/// The query of an operator, or of every document without one. `root` is the path of the `returnScope`.
fn built(operator: Option<&dyn Operator>, engine: &Engine, root: Option<&str>) -> Result<Query, String> {
    operator.map_or(Ok(Query::MatchAll), |operator| in_scope(root, || operator.query(engine)))
}

impl Count {
    /// The count that a reply shows. `lowerBound` stops counting beyond the threshold, or beyond
    /// the first batch if that is larger (`TopScoreDocCollectorManager`), unless `counts_all`.
    fn shown(&self, total: usize, batch: usize, counts_all: bool) -> i64 {
        i64::try_from(total.min(self.enough(batch, counts_all))).unwrap_or(i64::MAX)
    }

    /// The number of matches beyond which the count that a reply shows stays the same.
    fn enough(&self, batch: usize, counts_all: bool) -> usize {
        let exact = self.kind == CountKind::Total || counts_all;
        if exact { usize::MAX } else { usize::try_from(self.threshold).unwrap_or(usize::MAX).max(batch).saturating_add(1) }
    }
}

impl SearchQuery {
    /// Whether `lowerBound` counts every match. Facets read every match. A sort on the score
    /// does too wherever Java 1.80.0 gives the same count on every build: led by the ascending
    /// score, nothing skips documents (`RelevanceComparator` has no competitive iterator and
    /// `TopFieldCollector.java:340-351` sets no minimum score), and on 3000 documents any sort with
    /// the score counted every match. On more documents Java skips some under the descending score
    /// or a field before the score, and how many changes from build to build.
    fn counts_all(&self) -> bool {
        self.facets.is_some() || self.sort.as_ref().is_some_and(Sort::uses_score)
    }

    /// Checks that the options and the operator go together, which needs no index. `omit_rows` is
    /// whether the client only wants the metadata.
    pub fn validate(&self, omit_rows: bool) -> Result<(), String> {
        if self.return_scope.is_some() && !self.return_stored_source && !omit_rows {
            return Err("Set returnStoredSource to true if returnScope is non-empty".to_owned());
        }
        self.searched().map_or(Ok(()), |operator| operator.validate(self.scope()))?;
        let aggregation = self.facets.as_ref().filter(|facets| facets.mode == Mode::Aggregation);
        match aggregation.zip(self.sort.as_ref()) {
            Some((facets, _)) if !facets.uses_first_or_last() => {
                Err("sort (or sortBetaV1) is only supported when at least one 'first' or 'last' aggregation metric is specified".to_owned())
            }
            Some((_, sort)) if sort.uses_score() => Err(
                "'first' and 'last' aggregation metrics only support sorting by document fields; a $meta sort component is not supported"
                    .to_owned(),
            ),
            _ => Ok(()),
        }
    }

    /// The operator that the query runs.
    fn searched(&self) -> Option<&dyn Operator> {
        self.operator.as_deref().or(self.facets.as_ref().and_then(|facets| facets.operator.as_deref()))
    }

    /// 1 or -1 per key of the order of the results, if it is not the default one
    /// (`SearchQuery.sortSpec`).
    pub fn directions(&self) -> Option<Vec<i32>> {
        let before = matches!(self.after, Some((_, paginate::Direction::Before)));
        match &self.sort {
            Some(sort) => Some(sort.directions().map(|order| if before { -order } else { order }).collect()),
            None => before.then(|| vec![1]),
        }
    }

    /// The operator that the query runs, to resolve a text in it into a vector.
    pub fn operator_mut(&mut self) -> Option<&mut (dyn Operator + 'static)> {
        match &mut self.operator {
            Some(operator) => Some(operator.as_mut()),
            None => self.facets.as_mut()?.operator.as_deref_mut(),
        }
    }

    /// The path of the embedded documents to return in place of root documents.
    fn scope(&self) -> Option<&str> {
        self.return_scope.as_ref().map(|scope| scope.path.as_str())
    }

    /// The document that has the operator: the query itself, or the one in its collector.
    fn operator_source(&self) -> &Document {
        let collector = self.source.get_document("facet").ok();
        collector.and_then(|collector| collector.get_document("operator").ok()).unwrap_or(&self.source)
    }

    fn check_return_scope(&self, path: &str, definition: &Document) -> Result<(), String> {
        let mappings = definition.get_document("mappings").ok();
        let mapping = path.split('.').fold(mappings, |parent, name| parent?.get_document("fields").ok()?.get_document(name).ok());
        let is_embedded = |mapping: &&Document| {
            mapping.get_str("type").is_ok_and(|kind| kind == "embeddedDocuments") && mapping.contains_key("storedSource")
        };
        if mapping.filter(is_embedded).is_none() {
            return Err(format!("returnScope path '{path}' must be indexed as embeddedDocument with a non-empty storedSource definition"));
        }
        let facets = || self.facets.iter().flat_map(|facets| &facets.facets).map(|(_, facet)| facet);
        if facets().any(|facet| facet.scope.is_some()) {
            return Err("embeddedDocument-scoped facets are not supported together with a top-level returnScope. Remove returnScope, or remove the embeddedDocument block from the facet.".to_owned());
        }
        let mut metrics = facets().flat_map(|facet| facet.metrics());
        if metrics.any(|(_, metric)| matches!(metric.operation, Operation::Min | Operation::Max)) {
            return Err("Multi-typed aggregation over embedded documents is not supported.".to_owned());
        }
        Ok(())
    }

    /// The counts of facets in [`Mode::Counts`] over the matches: the document for `SEARCH_META`,
    /// or rows for mongos when `intermediate`.
    fn count_facets(
        &self,
        facets: &Facets,
        engine: &Engine,
        matches: &impl buckets::Counted,
        intermediate: bool,
    ) -> Result<(Document, Vec<Document>), String> {
        let counts = buckets::count(facets, engine, self.scope(), matches, intermediate)?;
        Ok(if intermediate { (Document::new(), buckets::to_rows(counts)) } else { (buckets::to_document(counts), Vec::new()) })
    }

    /// The facets over the matches: the document for `SEARCH_META`, or rows for mongos when
    /// `intermediate`. `ordered` has the matches in the order of the sort, if a facet needs that.
    fn collect(
        &self,
        facets: &Facets,
        engine: &Engine,
        definition: &Document,
        matches: &Matches,
        ordered: Vec<Hit>,
        intermediate: bool,
    ) -> Result<(Document, Vec<Document>), String> {
        if facets.mode == Mode::Counts {
            return self.count_facets(facets, engine, matches, intermediate);
        }
        let member = |(rank, doc)| Member { doc, rank, multiple: false };
        let mut members: Vec<Member> = match &self.sort {
            Some(_) => ordered.iter().map(|hit| hit.doc).enumerate().map(member).collect(),
            None => matches.iter().map(|(doc, _)| *doc).enumerate().map(member).collect(),
        };
        members.sort_unstable_by_key(|member| member.doc);
        let reversed = matches!(self.after, Some((_, paginate::Direction::Before)));
        // The reversed relevance is sorted too, by a score key that no first or last metric takes:
        // the rows get the names of a sorted query.
        let sort_values = match &self.sort {
            Some(_) => Some(ordered.into_iter().map(|hit| hit.sort_values).collect()),
            None => (intermediate && reversed).then(Vec::new),
        };
        let input = Input { engine, definition, return_stored_source: self.return_stored_source, sort_values };
        input.validate(&facets.facets)?;
        if intermediate && reversed && self.sort.is_none() && input.takes_ordered(&facets.facets, &members)? {
            // The key of the reversed relevance is a score, which the reference's first and last
            // metrics fail on as the first document reaches them.
            return Err("Sort key component 0 is not a BsonValue: 0.0".to_owned());
        }
        Ok(match intermediate {
            true => (Document::new(), input.to_rows(&facets.facets, &members)?),
            false => (input.to_document(&facets.facets, &members)?, Vec::new()),
        })
    }
}

#[cfg(test)]
mod scratch;
#[cfg(test)]
mod tests;
