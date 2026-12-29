//! A query as the tree of Lucene queries the reference builds for it. Explain output shows that
//! tree after Lucene's rewrite, and score details name its nodes.

mod convert;

use bson::{Bson, Document, doc};

use crate::engine::{Label, Occur, OrElse, Query, Wrapper};
use crate::java;
pub use convert::{Converter, knn, only_required};

impl Query {
    /// `Query.toString`.
    pub fn text(&self) -> String {
        let inner = |query: &Self| if query.clauses().is_some() { format!("({})", query.text()) } else { query.text() };
        match self {
            Self::MatchAll => "*:*".to_owned(),
            Self::Boost(query, boost) => format!("({})^{}", query.text(), java::number(*boost)),
            Self::Constant(query) => format!("ConstantScore({})", query.text()),
            Self::Function(query, source) => format!("FunctionScoreQuery({}, scored by {source})", query.text()),
            Self::Embedded(_, query, _) => format!("ToParentBlockJoinQuery ({})", query.text()),
            Self::Descendants(_, query) => format!("ToChildBlockJoinQuery ({})", query.text()),
            Self::Boolean(clauses) => {
                clauses.iter().map(|(occur, query)| format!("{}{}", symbol(*occur), inner(query))).collect::<Vec<_>>().join(" ")
            }
            Self::AtLeast(minimum, clauses) => format!("({})~{minimum}", Self::Boolean(clauses.clone()).text()),
            Self::DisMax(queries, tie_breaker) => {
                let suffix = if *tie_breaker == 0.0 { String::new() } else { format!("~{}", java::number(*tie_breaker)) };
                format!("({}){suffix}", queries.iter().map(inner).collect::<Vec<_>>().join(" | "))
            }
            Self::Labeled(label, query) => match label {
                Label::Leaf(leaf) => leaf.text.clone(),
                Label::Wrapper(Wrapper::DisableBulkScorer) => format!("DisableBulkScorerQuery({})", query.text()),
                Label::Wrapper(Wrapper::Operator(_)) => format!("(Wrapped ({})", query.text()),
                Label::Wrapper(Wrapper::ScoreDetails) => format!("ScoreDetailsWrapped ({})", query.text()),
                Label::OrElse(OrElse::DocValues, values) => {
                    format!("IndexOrDocValuesQuery(indexQuery={}, dvQuery={})", query.text(), values.text())
                }
                Label::OrElse(OrElse::IndexSort, _) => format!("NullnessAwareIndexSortRangeQuery({})", query.text()),
                _ => query.text(),
            },
            // The converter leaves none of these.
            Self::Terms(..)
            | Self::Phrase(..)
            | Self::Span(_)
            | Self::Typed(..)
            | Self::Exists(_)
            | Self::Matching(..)
            | Self::Nearest(..)
            | Self::Graph(..) => String::new(),
        }
    }

    /// `QueryExplainInformation`. The clauses right below boolean and dismax queries are
    /// `sorted` by their text, as the reference does from the top of the tree.
    pub fn explain(&self, stats: &mut dyn FnMut() -> Option<Document>, path: Option<&str>, sorted: bool) -> Document {
        let path = match self {
            Self::Labeled(Label::Wrapper(Wrapper::Operator(own)), query) if !query.is("SpanNotQuery") => {
                return query.explain(stats, own.as_deref(), sorted);
            }
            // The reference shows the operator itself when its query has more than one child in the
            // tree of its weights (`unwrapChildNodeIfSingleChild`), as a `SpanNotQuery` has.
            Self::Labeled(Label::Wrapper(Wrapper::Operator(own)), _) => own.as_deref(),
            _ => path,
        };
        let mut document: Document = path.map(|path| ("path".to_owned(), path.into())).into_iter().collect();
        // Parents report before their children.
        let stats_of_this = stats();
        let mut list = |queries: &mut dyn Iterator<Item = &Self>, sorted: bool| {
            let mut queries: Vec<Document> = queries.map(|query| query.explain(stats, None, sorted)).collect();
            if sorted {
                queries.sort_by_cached_key(|query| Bson::from(query.clone()).into_relaxed_extjson().to_string());
            }
            queries
        };
        let mut one = |query: &Self| list(&mut std::iter::once(query), false).pop().unwrap_or_default();
        let (class, args) = match self {
            Self::Boost(query, boost) => ("BoostQuery", doc! {"query": one(query), "boost": f64::from(*boost)}),
            Self::Constant(query) => ("ConstantScoreQuery", doc! {"query": one(query)}),
            Self::Function(query, source) => ("FunctionScoreQuery", doc! {"scoreFunction": source.to_string(), "query": one(query)}),
            Self::Embedded(_, query, _) => ("WrappedToParentBlockJoinQuery", doc! {"query": one(query)}),
            Self::Descendants(_, query) => ("WrappedToChildBlockJoinQuery", doc! {"query": one(query)}),
            Self::Boolean(clauses) | Self::AtLeast(_, clauses) => {
                let mut of = |wanted| list(&mut clauses.iter().filter(|(occur, _)| *occur == wanted).map(|(_, query)| query), sorted);
                let mut args = doc! {"must": of(Occur::Must), "mustNot": of(Occur::MustNot), "should": of(Occur::Should)};
                let minimum = self.clauses().map_or(0, |(minimum, _)| minimum);
                args.extend(doc! {"filter": of(Occur::Filter), "minimumShouldMatch": i32::try_from(minimum).unwrap_or(i32::MAX)});
                ("BooleanQuery", args)
            }
            Self::DisMax(queries, tie_breaker) => {
                ("DisjunctionMaxQuery", doc! {"disjuncts": list(&mut queries.iter(), sorted), "tieBreaker": f64::from(*tie_breaker)})
            }
            Self::Labeled(label, query) => match label {
                Label::Leaf(leaf) => match &leaf.args {
                    Some(args) => (leaf.class, args.clone()),
                    None => ("DefaultQuery", doc! {"queryType": leaf.class}),
                },
                Label::Wrapper(Wrapper::Blended) => ("MultiTermQueryConstantScoreBlendedWrapper", doc! {"queries": [one(query)]}),
                Label::Wrapper(Wrapper::DisableBulkScorer) => ("DisableBulkScorerQuery", doc! {"query": one(query)}),
                Label::Wrapper(Wrapper::Operator(_)) => ("DefaultQuery", doc! {"queryType": "WrappedQuery"}),
                Label::OrElse(OrElse::DocValues, values) => ("IndexOrDocValuesQuery", doc! {"query": [one(query), one(values)]}),
                Label::OrElse(OrElse::IndexSort, values) => {
                    ("NullnessAwareIndexSortRangeQuery", doc! {"useIndexSort": false, "query": [one(query), one(values)]})
                }
                _ => return one(query),
            },
            Self::MatchAll => ("MatchAllDocsQuery", doc! {}),
            Self::Terms(..)
            | Self::Phrase(..)
            | Self::Span(_)
            | Self::Typed(..)
            | Self::Exists(_)
            | Self::Matching(..)
            | Self::Nearest(..)
            | Self::Graph(..) => return document,
        };
        document.extend(doc! {"type": class, "args": args});
        document.extend(stats_of_this.map(|stats| ("stats".to_owned(), stats.into())));
        document
    }
}

/// `BooleanClause.Occur.toString`.
pub fn symbol(occur: Occur) -> &'static str {
    match occur {
        Occur::Must => "+",
        Occur::Filter => "#",
        Occur::Should => "",
        Occur::MustNot => "-",
    }
}

#[cfg(test)]
mod tests {
    use bson::{Document, doc};

    use super::*;
    use crate::engine::Engine;

    /// The type of the filter that explain shows for a `vectorSearch` operator over `documents`.
    fn filter_type(documents: &[Document]) -> String {
        let definition =
            doc! {"mappings": {"dynamic": true, "fields": {"k": {"type": "knnVector", "dimensions": 2, "similarity": "euclidean"}}}};
        let parsed = crate::definition::parse_stored(crate::definition::IndexKind::Search, &definition).unwrap();
        let mut engine = Engine::new("default", &definition).with_vectors(crate::engine::vector::Schema::from(&parsed));
        let read = engine.read(&documents.iter().collect::<Vec<_>>(), |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        let search =
            doc! {"vectorSearch": {"path": "k", "queryVector": [1.0, 0.0], "limit": 2, "exact": true, "filter": {"exists": {"path": "n"}}}};
        let operator = crate::query::parse_operator(&crate::bsonx::Context::root(), &search).unwrap();
        let query = Converter::new(&engine, &definition, true).convert(&operator.query(&engine).unwrap(), None);
        let explained = query.rewrite().explain(&mut || None, None, true);
        let exact = explained.get_document("args").unwrap().get_array("query").unwrap()[0].as_document().unwrap().clone();
        exact.get_document("args").unwrap().get_document("filter").unwrap().get_str("type").unwrap().to_owned()
    }

    // Checked against the reference: `FieldExistsQuery` matches all when every document has the
    // vector, and a lone filter left by the rewrite scores 0.
    #[rstest::rstest]
    #[case::every_document_has_the_vector(&[doc! {"_id": 1, "k": [1.0, 0.0], "n": 1}, doc! {"_id": 2, "k": [0.0, 1.0]}], "BoostQuery")]
    #[case::one_has_none(&[doc! {"_id": 1, "k": [1.0, 0.0], "n": 1}, doc! {"_id": 2, "n": 2}], "BooleanQuery")]
    fn the_vector_check_of_a_filter_goes_when_every_document_has_the_vector(#[case] documents: &[Document], #[case] expected: &str) {
        assert_eq!(filter_type(documents), expected);
    }

    // Checked against the reference: the int64 part of a number query reads the flag only when an
    // integer lies between the bounds.
    #[rstest::rstest]
    #[case::an_integer(doc! {"equals": {"path": "n", "value": 2}}, 2)]
    #[case::a_fraction(doc! {"equals": {"path": "n", "value": 2.5}}, 1)]
    #[case::no_integer_in_the_range(doc! {"range": {"path": "n", "gte": 2.4, "lte": 2.6}}, 1)]
    #[case::past_the_last_integer(doc! {"equals": {"path": "n", "value": 1e300}}, 1)]
    fn a_number_query_reads_the_numeric_flag_once_per_type_it_can_match(#[case] search: Document, #[case] expected: usize) {
        let definition = doc! {"mappings": {"dynamic": false, "fields": {"n": {"type": "number"}}}};
        let mut engine = Engine::new("default", &definition);
        let read = engine.read(&[&doc! {"_id": 1, "n": 1}, &doc! {"_id": 2, "n": 2.5}], |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        let operator = crate::query::parse_operator(&crate::bsonx::Context::root(), &search).unwrap();
        let converter = Converter::new(&engine, &definition, true);
        converter.convert(&operator.query(&engine).unwrap(), None);
        let flags = converter.evaluated_flags();
        let numeric = flags.iter().filter(|flag| flag.get_str("featureFlag").is_ok_and(|name| name.ends_with("numericV2Semantics")));
        assert_eq!(numeric.count(), expected);
    }

    // Checked against the reference: only an exact search under a score function or a constant
    // score is not scored in bulk.
    #[rstest::rstest]
    #[case::no_score(None, true)]
    #[case::a_boost(Some(doc! {"boost": {"value": 2}}), true)]
    #[case::a_constant(Some(doc! {"constant": {"value": 1}}), false)]
    fn an_exact_search_reads_the_bulk_scoring_flag_unless_its_score_is_replaced(#[case] score: Option<Document>, #[case] expected: bool) {
        let definition = doc! {"mappings": {"fields": {"k": {"type": "knnVector", "dimensions": 2, "similarity": "euclidean"}}}};
        let parsed = crate::definition::parse_stored(crate::definition::IndexKind::Search, &definition).unwrap();
        let mut engine = Engine::new("default", &definition).with_vectors(crate::engine::vector::Schema::from(&parsed));
        let read = engine.read(&[&doc! {"_id": 1, "k": [1.0, 0.0]}], |_| ());
        read.into_iter().for_each(|(analyzed, _)| engine.append(analyzed));
        let mut search = doc! {"path": "k", "queryVector": [1.0, 0.0], "limit": 1, "exact": true};
        search.extend(score.map(|score| ("score".to_owned(), score.into())));
        let operator = crate::query::parse_operator(&crate::bsonx::Context::root(), &doc! {"vectorSearch": search}).unwrap();
        let converter = Converter::new(&engine, &definition, true);
        converter.convert(&operator.query(&engine).unwrap(), None);
        let flags = converter.evaluated_flags();
        let bulk =
            flags.iter().any(|flag| flag.get_str("featureFlag").is_ok_and(|name| name.ends_with("enableExactVectorSearchBulkScoring")));
        assert_eq!(bulk, expected);
    }
}
