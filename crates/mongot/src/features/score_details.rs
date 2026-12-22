//! `scoreDetails`: how the score of a hit comes about, as Lucene's `Weight.explain` tells it
//! (`LuceneScoreDetailsManager`, `ScoreDetailsWrappedQuery`, `query/weights`).

mod similarity;

use std::cell::RefCell;
use std::collections::HashMap;

use bson::{Document, doc};

use super::lucene::{Converter, symbol};
use crate::engine::{
    Aggregate, DocId, Engine, Expression, FieldName, Label, Leaf, Matches, NEAR, Occur, Predicate, Query, Similarity, Value, Wrapper,
    scored_as,
};
use crate::java;
use crate::query::vector::EXACT;

/// Explains the scores of one query.
pub struct ScoreDetails<'a> {
    engine: &'a Engine,
    query: Query,
    /// The simple name of the searcher's similarity.
    similarity: &'static str,
    /// What the leaves of the query match, by their text.
    matches: RefCell<HashMap<(String, String), Matches>>,
}

/// Lucene's `Explanation`.
#[derive(Debug, Clone, PartialEq)]
struct Explanation {
    matched: bool,
    value: f64,
    description: String,
    details: Vec<Explanation>,
}

impl Explanation {
    fn hit(value: impl Into<f64>, description: impl Into<String>, details: Vec<Self>) -> Self {
        Self { matched: true, value: value.into(), description: description.into(), details }
    }

    fn miss(description: impl Into<String>, details: Vec<Self>) -> Self {
        Self { matched: false, value: 0.0, description: description.into(), details }
    }

    fn document(&self) -> Document {
        let details: Vec<Document> = self.details.iter().map(Self::document).collect();
        doc! {"value": f64::from(narrow(self.value)), "description": &self.description, "details": details}
    }
}

/// The boost in effect, and whether the clause counts in the score.
#[derive(Debug, Clone, Copy)]
struct Boost {
    value: f32,
    scored: bool,
}

const SCORED: Boost = Boost { value: 1.0, scored: true };
const UNSCORED: Boost = Boost { value: 1.0, scored: false };

impl Boost {
    fn scored(self) -> Option<f32> {
        self.scored.then_some(self.value)
    }
}

impl<'a> ScoreDetails<'a> {
    pub fn new(engine: &'a Engine, definition: &'a Document, query: &Query, root: Option<&str>) -> Self {
        let query = wrap(Converter::new(engine, definition, false).convert(query, root)).rewrite();
        let similarity = if engine.has_similarity() { "SimilarityWrapper" } else { "BM25Similarity" };
        Self { engine, query, similarity, matches: RefCell::default() }
    }

    pub fn of(&self, doc: DocId) -> Document {
        self.explain(&self.query, doc, SCORED).document()
    }

    fn explain(&self, query: &Query, doc: DocId, boost: Boost) -> Explanation {
        match (query, boost.scored()) {
            (Query::Labeled(Label::Leaf(leaf), inner), _) => self.leaf(leaf, inner, doc, boost),
            (Query::Labeled(Label::OrElse(_, values), _), _) => self.explain(values, doc, boost),
            (Query::Labeled(Label::Wrapper(Wrapper::Blended), inner), _) => {
                constant(self.explain(inner, doc, UNSCORED).matched, query.text(), boost.value, doc)
            }
            (Query::Labeled(Label::Wrapper(Wrapper::ScoreDetails), inner), _) => {
                let found = self.explain(inner, doc, boost);
                let description = self.description(inner).filter(|_| found.matched);
                Explanation { description: description.unwrap_or(found.description), ..found }
            }
            (Query::Labeled(_, inner), _) => self.explain(inner, doc, boost),
            (Query::Boolean(clauses), _) => self.boolean(0, clauses, doc, boost),
            (Query::AtLeast(minimum, clauses), _) => self.boolean(*minimum, clauses, doc, boost),
            (Query::DisMax(queries, tie_breaker), _) => {
                let found: Vec<Explanation> = queries.iter().map(|query| self.explain(query, doc, boost)).collect();
                let (matching, others): (Vec<_>, Vec<_>) = found.into_iter().partition(|found| found.matched);
                if matching.is_empty() {
                    return Explanation::miss("No matching clause", others);
                }
                let max = matching.iter().map(|found| found.value).fold(0.0, f64::max);
                let rest = matching.iter().map(|found| found.value).sum::<f64>() - max;
                let description = match tie_breaker {
                    0.0 => "max of:".to_owned(),
                    tie_breaker => format!("max plus {} times others of:", java::number(*tie_breaker)),
                };
                Explanation::hit(narrow(max + rest * f64::from(*tie_breaker)), description, matching)
            }
            (Query::Constant(inner), Some(boost)) => constant(self.explain(inner, doc, UNSCORED).matched, query.text(), boost, doc),
            (Query::Function(inner, source), Some(boost)) => self.function(query, source, inner, doc, boost),
            (Query::Constant(inner) | Query::Function(inner, _), None) => self.explain(inner, doc, UNSCORED),
            (Query::Boost(inner, own), _) => self.explain(inner, doc, Boost { value: boost.value * own, ..boost }),
            (Query::Embedded(_, inner, aggregate), _) => {
                let children = self.engine.descendants(doc).map(|child| self.explain(inner, child, boost));
                let children: Vec<Explanation> = children.filter(|child| child.matched).collect();
                let scores: Vec<f64> = children.iter().map(|child| child.value).collect();
                // The first of equally good children explains the parent.
                let better = |a: Explanation, b: Explanation| {
                    let replaces = if *aggregate == Aggregate::Minimum { b.value < a.value } else { b.value > a.value };
                    if replaces { b } else { a }
                };
                match children.into_iter().reduce(better) {
                    Some(child) => {
                        let (base, own) = self.engine.lucene_doc(doc);
                        let last = (base + own).saturating_sub(1);
                        let first = (last + 1).saturating_sub(self.engine.descendants(doc).fold(0, |count, _| count + 1));
                        let count = scores.len();
                        let description = format!(
                            "Score based on {count} child docs in range from {first} to {last}, using score mode {}",
                            aggregate.mode()
                        );
                        Explanation::hit(aggregate.of(&scores), description, vec![child])
                    }
                    None => Explanation::miss("Not a match", Vec::new()),
                }
            }
            (Query::Descendants(path, inner), _) => {
                let ancestor = self.engine.lineage(doc).find(|(_, own)| *own == path.as_deref());
                let found = ancestor.map(|(ancestor, _)| (ancestor, self.explain(inner, ancestor, boost)));
                match found.filter(|(_, found)| found.matched) {
                    Some((ancestor, found)) => {
                        let (base, own) = self.engine.lucene_doc(ancestor);
                        Explanation::hit(found.value, format!("Score based on parent document {}", base + own), vec![found])
                    }
                    None => Explanation::miss("Not a match", Vec::new()),
                }
            }
            _ => constant(self.engine.element(doc).is_some(), query.text(), boost.value, doc),
        }
    }

    /// What `WrappedExplainWeight` says instead of Lucene, which names internal document ids.
    fn description(&self, query: &Query) -> Option<String> {
        let scored = scored(query);
        let mut inner = scored;
        while let Query::Boost(query, _) | Query::Constant(query) | Query::Function(query, _) = inner {
            inner = query;
        }
        let (leaf, query) = match inner {
            Query::Embedded(..) => return Some("Score based on child docs, best match:".to_owned()),
            Query::Labeled(Label::Leaf(leaf), query) => (leaf, query.as_ref()),
            _ => return None,
        };
        let similarity = match (leaf.class, query) {
            ("TermQuery", Query::Terms(field, ..)) if std::ptr::eq(inner, scored) => match self.engine.similarity(field) {
                Similarity::Boolean => "BooleanSimilarity",
                Similarity::StableTfl => "StableTflSimilarity",
                Similarity::Bm25 => "BM25Similarity",
            },
            ("TermQuery", _) => self.similarity,
            ("PhraseQuery" | "MultiPhraseQuery", _) if std::ptr::eq(inner, scored) => self.similarity,
            _ => return None,
        };
        Some(format!("{} [{similarity}], result of:", scored.text()))
    }

    fn boolean(&self, minimum: u32, clauses: &[(Occur, Query)], doc: DocId, boost: Boost) -> Explanation {
        let (mut details, mut failed) = (Vec::new(), false);
        let (mut required, mut optional, mut matching, mut optional_matches) = (0.0, 0.0, 0, 0);
        for (occur, query) in clauses {
            let scoring = matches!(occur, Occur::Must | Occur::Should);
            let found = if boost.scored && scoring {
                self.explain(query, doc, boost)
            } else {
                // The query cache, which explains itself like a constant, sits around a clause that does not score.
                constant(self.explain(query, doc, UNSCORED).matched, matched_by(query).text(), 1.0, doc)
            };
            match (occur, found.matched) {
                (Occur::Must | Occur::Should, true) => {
                    *(if *occur == Occur::Must { &mut required } else { &mut optional }) += found.value;
                    optional_matches += u32::from(*occur == Occur::Should);
                    matching += 1;
                    details.push(found);
                }
                (Occur::Filter, true) => {
                    matching += 1;
                    let zero = Explanation::hit(0.0, format!("{} clause", symbol(Occur::Filter)), Vec::new());
                    details.push(Explanation::hit(0.0, "match on required clause, product of:", vec![zero, found]));
                }
                (Occur::MustNot, true) => {
                    failed = true;
                    details.push(Explanation::miss(format!("match on prohibited clause ({})", query.text()), vec![found]));
                }
                (Occur::Must | Occur::Filter, false) => {
                    failed = true;
                    details.push(Explanation::miss(format!("no match on required clause ({})", query.text()), vec![found]));
                }
                (Occur::Should | Occur::MustNot, false) => {}
            }
        }
        if failed {
            Explanation::miss("Failure to meet condition(s) of required/prohibited clause(s)", details)
        } else if matching == 0 {
            Explanation::miss("No matching clauses", details)
        } else if optional_matches < minimum {
            Explanation::miss(format!("Failure to match minimum number of optional clauses: {minimum}"), details)
        } else {
            let alone = clauses.iter().filter(|(occur, _)| *occur != Occur::MustNot).count() == 1;
            // The scorer narrows the sum of each kind of clause before it adds them. Clauses that
            // are not scored are not summed.
            let sum = if boost.scored || alone { narrow(required) + narrow(optional) } else { 0.0 };
            Explanation::hit(sum, "sum of:", details)
        }
    }

    fn function(&self, query: &Query, source: &Expression, inner: &Query, doc: DocId, boost: f32) -> Explanation {
        let score = self.explain(inner, doc, if source.uses_score() { SCORED } else { UNSCORED });
        if !score.matched {
            return score;
        }
        let number = |path: &str| self.engine.number(path, doc);
        let value = source.value(score.value, &number);
        let explained = match source {
            Expression::Score(_) => score,
            Expression::Boost(_) => {
                let path = source.paths().first().copied().unwrap_or_default().to_owned();
                Explanation::hit(value, "product of:", vec![score, part(source.value(1.0, &number), path)])
            }
            Expression::Near(near) => {
                let variable = |number: f64| part(number, format!("constant({})", java::number(number)));
                let found = part(number(&near.path).unwrap_or_default(), format!("double({})", near.field));
                Explanation::hit(value, format!("{NEAR}, computed from:"), vec![variable(near.pivot), variable(near.origin), found])
            }
            _ => part(value, source.to_string()),
        };
        let (value, explained) = if value < 0.0 {
            let minimum = part(0.0, "minimum score");
            (0.0, Explanation::hit(0.0, "truncated score, max of:", vec![minimum, explained]))
        } else if value.is_nan() {
            let description = "score, computed as (score == NaN ? 0 : score) since NaN is an illegal score from:";
            (0.0, Explanation::hit(0.0, description, vec![explained]))
        } else {
            (value, explained)
        };
        if boost == 1.0 {
            return Explanation::hit(explained.value, format!("weight({}), result of:", query.text()), vec![explained]);
        }
        let details = vec![part(boost, "boost"), explained];
        Explanation::hit(narrow(value * f64::from(boost)), format!("weight({}), product of:", query.text()), details)
    }

    fn leaf(&self, leaf: &Leaf, query: &Query, doc: DocId, boost: Boost) -> Explanation {
        // The text of a query on distances leaves the path out.
        let path = if let Query::Typed(path, _) = query { path.clone() } else { String::new() };
        let found = |frequencies: bool| {
            let mut matches = self.matches.borrow_mut();
            let find = || if frequencies { query.frequencies(self.engine) } else { query.everywhere(self.engine) };
            let matches = matches.entry((path, leaf.text.clone())).or_insert_with(find);
            matches.binary_search_by_key(&doc, |found| found.0).ok().and_then(|at| matches.get(at)).map(|found| found.1)
        };
        let (base, own) = self.engine.lucene_doc(doc);
        let weigh = |explained: Explanation| {
            let description = format!("weight({} in {own}) [{}], result of:", leaf.text, self.similarity);
            Explanation::hit(explained.value, description, vec![explained])
        };
        match (query, boost.scored()) {
            _ if leaf.class == "MatchNoDocsQuery" => {
                let reason = leaf.text.trim_start_matches("MatchNoDocsQuery(\"").trim_end_matches("\")");
                Explanation::miss(reason, Vec::new())
            }
            (Query::Nearest(_, searched, _), _) => match found(false) {
                Some(score) if leaf.text.starts_with(EXACT) => {
                    Explanation::hit(score, leaf.text.clone(), vec![part(1.0, self.searched(&leaf.text, *searched))])
                }
                Some(score) => part(score * boost.value, format!("within top {searched} docs")),
                None => Explanation::miss("not in top docs", Vec::new()),
            },
            (Query::Graph(..), _) => match found(false) {
                Some(score) => part(score, leaf.text.clone()),
                None => Explanation::miss(leaf.text.clone(), Vec::new()),
            },
            (Query::Terms(field, terms, doc_freq), boost) if matches!(leaf.class, "TermQuery" | "SynonymQuery") => {
                let Some(freq) = self.engine.term_freq(field, terms, doc) else {
                    return Explanation::miss("no matching term", Vec::new());
                };
                let Some(boost) = boost else {
                    let freq = part(1.0, "freq, occurrences of term within document");
                    return weigh(Explanation::hit(0.0, "score(freq=1.0), with freq of:", vec![freq]));
                };
                let known = self.engine.known(field, terms.iter().map(String::as_str)).into_iter().map(|(_, count)| count).max();
                let term = (scored_as(terms), doc_freq.0.or(known).unwrap_or_default());
                let description = match terms.as_slice() {
                    [_] => "freq, occurrences of term within document".to_owned(),
                    _ => format!("termFreq={}", java::number(freq)),
                };
                weigh(self.term(field, &[term], (freq, description), doc, boost))
            }
            (Query::Phrase(field, positions, _), boost) => {
                let Some(freq) = found(true) else {
                    let all = positions.iter().all(|(_, terms)| self.engine.term_freq(field, terms, doc).is_some());
                    return Explanation::miss(if all { "no matching phrase" } else { "no matching terms" }, Vec::new());
                };
                let terms = positions.iter().flat_map(|(_, terms)| terms).map(String::as_str);
                weigh(self.phrase(field, terms, freq, doc, boost))
            }
            (Query::Span(span), boost) => {
                let mut terms = std::collections::BTreeSet::new();
                span.terms(&mut terms);
                let (Some(freq), Some((field, _))) = (found(true), terms.first()) else {
                    return Explanation::miss("no matching term", Vec::new());
                };
                if boost.is_none() {
                    return part(0.0, format!("match {} in {} without score", leaf.text, base + own));
                }
                weigh(self.phrase(field, terms.iter().map(|(_, term)| *term), freq, doc, boost))
            }
            (Query::Typed(path, Predicate::Near(origin, pivot)), Some(boost)) => match found(false) {
                Some(score) => self.near(path, origin, *pivot, score * boost, doc, boost),
                None => Explanation::miss(format!("Document {doc} doesn't have a value for field {path}"), Vec::new()),
            },
            _ => constant(found(false).is_some(), leaf.text.clone(), boost.value, doc),
        }
    }

    /// The query that finds the documents for an exact vector search without a filter, which has
    /// `found` of them.
    fn searched(&self, search: &str, found: usize) -> String {
        let field = search.trim_start_matches(EXACT).trim_start_matches(':').rsplit_once('[').map_or("", |(field, _)| field);
        if u64::try_from(found) == Ok(self.engine.num_docs()) && !self.engine.has_embedded() {
            "*:*".to_owned()
        } else {
            format!("FieldExistsQuery [field={field}]")
        }
    }

    fn phrase<'t>(
        &self,
        field: &FieldName,
        terms: impl Iterator<Item = &'t str>,
        freq: f32,
        doc: DocId,
        boost: Option<f32>,
    ) -> Explanation {
        let description = format!("phraseFreq={}", java::number(freq));
        match boost {
            Some(boost) => self.term(field, &self.engine.known(field, terms), (freq, description), doc, boost),
            None => Explanation::hit(1.0, format!("score(freq={}), with freq of:", java::number(freq)), vec![part(freq, description)]),
        }
    }

    /// `SimScorer.explain` of the similarity of the field, for terms each with the number of
    /// documents it is in.
    fn term(&self, field: &FieldName, terms: &[(&str, usize)], (freq, description): (f32, String), doc: DocId, boost: f32) -> Explanation {
        let Some(statistics) = self.engine.statistics(field) else {
            return Explanation::miss("no matching term", Vec::new());
        };
        let length = self.engine.length(field, doc);
        let freq = (freq, part(freq, description));
        match statistics.similarity {
            Similarity::Bm25 => similarity::bm25(&statistics, terms, freq, length, boost),
            Similarity::Boolean => Explanation::hit(boost, "score(BooleanWeight), computed from:", vec![part(boost, "boost, query boost")]),
            Similarity::StableTfl => similarity::stable_tfl(terms, freq, length, boost),
        }
    }

    /// `LongDistanceFeatureQuery` and `LatLonPointDistanceFeatureQuery`.
    #[expect(clippy::cast_precision_loss, clippy::cast_possible_truncation, clippy::as_conversions, reason = "Java's long casts")]
    fn near(&self, path: &str, origin: &Value, pivot: f64, score: f32, doc: DocId, boost: f32) -> Explanation {
        let points = [false, true].into_iter().flat_map(|multiple| self.engine.column(path, multiple));
        let own: Vec<_> = points.filter(|(other, _)| *other == doc).map(|(_, value)| value).collect();
        let mut details = vec![part(boost, "weight"), part(pivot, "pivotDistance")];
        if let Value::Point(lat, lon) = origin {
            details.extend([part(*lat, "originLat"), part(*lon, "originLon")]);
            let measured = own.iter().filter_map(|value| Some((value.meters(origin)?, value.as_ref())));
            // The nearest point of the document scores it.
            if let Some((distance, Value::Point(lat, lon))) = measured.min_by(|a, b| a.0.total_cmp(&b.0)) {
                details.extend([part(*lat, "current lat"), part(*lon, "current lon"), part(distance, "distance")]);
            }
            let description = "Distance score, computed as weight * pivotDistance / (pivotDistance + abs(distance)) from:";
            return Explanation::hit(score, description, details);
        }
        let number = |value: &Value| match value {
            Value::Date(value) | Value::Long(value) => Some(*value as f64),
            Value::Double(value) => Some(*value),
            _ => None,
        };
        let current = own.iter().find_map(|value| Some((number(value)?, value.as_ref())));
        // A document of an int64 field is scored by the long query, which got Java's long casts.
        if let (Value::Double(origin), Some((_, Value::Long(_)))) = (origin, current) {
            let truncated = |value: f64| value as i64 as f64;
            details = vec![part(boost, "weight"), part(truncated(pivot), "pivotDistance"), part(truncated(*origin), "origin")];
        } else {
            details.extend(number(origin).map(|origin| part(origin, "origin")));
        }
        details.extend(current.map(|(value, _)| part(value, "current value")));
        let description = "Distance score, computed as weight * pivotDistance / (pivotDistance + abs(value - origin)) from:";
        Explanation::hit(score, description, details)
    }
}

/// An explanation without details.
fn part(value: impl Into<f64>, description: impl Into<String>) -> Explanation {
    Explanation::hit(value, description, Vec::new())
}

/// `ConstantScoreWeight.explain`.
fn constant(matched: bool, text: String, boost: f32, doc: DocId) -> Explanation {
    match (matched, boost) {
        (false, _) => Explanation::miss(format!("{text} doesn't match id {doc}"), Vec::new()),
        (true, 1.0) => part(boost, text),
        (true, _) => Explanation::hit(boost, format!("{text}^{}", java::number(boost)), Vec::new()),
    }
}

/// `ScoreDetailsWrappedQuery.wrap`: queries that explain the queries inside them have those
/// wrapped too, which also keeps Lucene from merging nested boolean queries.
fn wrap(query: Query) -> Query {
    let boxed = |query: Box<Query>| Box::new(wrap(*query));
    let all = |clauses: Vec<(Occur, Query)>| clauses.into_iter().map(|(occur, query)| (occur, wrap(query))).collect();
    let query = match query {
        Query::Labeled(Label::Wrapper(Wrapper::DisableBulkScorer), inner) => return wrap(*inner),
        Query::Boolean(clauses) => Query::Boolean(all(clauses)),
        Query::AtLeast(minimum, clauses) => Query::AtLeast(minimum, all(clauses)),
        Query::DisMax(queries, tie_breaker) => Query::DisMax(queries.into_iter().map(wrap).collect(), tie_breaker),
        Query::Embedded(path, inner, aggregate) => Query::Embedded(path, boxed(inner), aggregate),
        Query::Descendants(path, inner) => Query::Descendants(path, boxed(inner)),
        other => other,
    };
    Query::wrapped(Wrapper::ScoreDetails, query)
}

/// The query whose weight does the matching, without those that only score.
fn matched_by(query: &Query) -> &Query {
    match query {
        Query::Labeled(Label::Wrapper(Wrapper::ScoreDetails), inner)
        | Query::Boost(inner, _)
        | Query::Constant(inner)
        | Query::Function(inner, _) => matched_by(inner),
        query => query,
    }
}

/// The query whose weight does the scoring: a boost passes its weight on.
fn scored(query: &Query) -> &Query {
    if let Query::Boost(inner, _) = query { scored(inner) } else { query }
}

#[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "Lucene computes in double and narrows to float")]
fn narrow(value: f64) -> f32 {
    value as f32
}

#[cfg(test)]
mod tests;
