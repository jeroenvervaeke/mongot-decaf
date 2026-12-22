//! The Lucene queries that the reference's query factories build for an engine query
//! (`index/lucene/query/*QueryFactory`).

mod points;
mod typed;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};

use bson::{Document, doc};

use crate::engine::{DocId, Engine, FieldName, Knn, Label, Leaf, MultiTerm, Occur, Predicate, Query, Span, Value, Wrapper};
use crate::java;
use crate::query::vector::EXACT;
use std::ops::Bound;

/// Turns engine queries into Lucene queries, and notes the dynamic feature flags that the
/// reference evaluates on the way.
pub struct Converter<'a> {
    engine: &'a Engine,
    definition: &'a Document,
    /// Whether operators get a node of their own, as in an explained query.
    operators: bool,
    flags: RefCell<Vec<Document>>,
    /// Whether the vector search being converted is under a score function.
    function_scored: Cell<bool>,
    /// The embedded documents that the query being converted runs on. The reference names the
    /// fields of a path after them, not after where the mappings embed the path.
    scope: RefCell<Option<String>>,
}

/// Where a query sits: the embedded documents it runs on and its path among compounds.
#[derive(Clone, Copy, Default)]
struct Place<'p> {
    root: Option<&'p str>,
    operator: &'p str,
}

/// The path explain shows for a string field.
fn shown_path(field: &FieldName) -> String {
    match &field.multi {
        Some(multi) if *field != FieldName::autocomplete(&field.path) => format!("{}.{multi}", field.path),
        _ => field.path.to_string(),
    }
}

impl<'a> Converter<'a> {
    pub fn new(engine: &'a Engine, definition: &'a Document, operators: bool) -> Self {
        Self { engine, definition, operators, flags: RefCell::default(), function_scored: Cell::default(), scope: RefCell::default() }
    }

    /// The Lucene query of an operator at the top of a query, or at the top of a scope.
    pub fn convert(&self, query: &Query, root: Option<&str>) -> Query {
        let node = self.in_scope(root, || self.node(query, Place { root, operator: "" }));
        if self.operators { Query::wrapped(Wrapper::Operator(None), node) } else { node }
    }

    /// The value of a dynamic feature flag.
    pub fn flag(&self, name: &str, fallback: bool) -> bool {
        let name = format!("mongot.featureFlag.{name}");
        let given = crate::overrides::dynamic_feature_flag(&name);
        let (value, field) = given.map_or((fallback, "Fallback"), |value| (value, "Phase"));
        self.flags.borrow_mut().push(doc! {"featureFlag": name, "evaluationResult": value, "decisiveField": field});
        value
    }

    /// Every flag evaluated so far, in order (`FeatureFlagEvaluationSpec`).
    pub fn evaluated_flags(&self) -> Vec<Document> {
        self.flags.borrow().clone()
    }

    fn node(&self, query: &Query, place: Place<'_>) -> Query {
        match query {
            Query::MatchAll => self.every_document(place).unwrap_or_else(|| Query::MatchAll),
            Query::Terms(field, terms, _) => self.terms(field, terms, query),
            Query::Phrase(field, positions, slop) => self.phrase(field, positions, *slop, query),
            Query::Span(span) => query.clone().leaf(span_class(span), None, self.span(span)),
            Query::Boolean(clauses) => self.boolean(0, clauses, place),
            Query::AtLeast(minimum, clauses) => self.boolean(*minimum, clauses, place),
            // The reference explains the search of a `vectorSearch` operator without its score.
            Query::Function(inner, _) | Query::Constant(inner) if self.operators && is_vector(inner) => {
                // An exact search under a score function or a constant score is not scored in bulk.
                self.function_scored.set(true);
                let node = self.node(inner, place);
                self.function_scored.set(false);
                node
            }
            Query::Boost(inner, _) if self.operators && is_vector(inner) => self.node(inner, place),
            Query::Boost(query, 1.0) => self.node(query, place),
            Query::Boost(query, boost) => self.node(query, place).boosted(*boost),
            Query::Constant(query) => self.in_values(query).unwrap_or_else(|| self.node(query, place).constant()),
            Query::Function(query, expression) => Query::Function(Box::new(self.node(query, place)), expression.clone()),
            Query::Typed(path, predicate) => self.typed(path, predicate, query),
            // Their labels say what these are to Lucene.
            Query::Matching(..) | Query::Nearest(..) | Query::Graph(..) => query.clone(),
            Query::Labeled(Label::Equals, equals) => match equals.as_ref() {
                Query::Typed(path, Predicate::Range(Bound::Included(value), _)) => self.equals(path, value, equals),
                other => self.node(other, place),
            },
            Query::DisMax(queries, tie_breaker) => {
                Query::DisMax(queries.iter().map(|query| self.node(query, place)).collect(), *tie_breaker)
            }
            Query::Exists(path) => {
                let exists = self.meta("fieldNames", path, query.clone());
                let filtered = |parent| Query::Boolean(vec![(Occur::Filter, parent), (Occur::Filter, exists.clone())]);
                self.every_document(place).map_or(exists.clone(), filtered).constant()
            }
            Query::Embedded(path, query, aggregate) => {
                let child = self.in_scope(Some(path), || self.node(query, Place { root: Some(path), ..place }));
                let disable = self.flag("disableBulkScorerQueryForEmbeddedDocumentChild", true);
                let child = if disable { Query::wrapped(Wrapper::DisableBulkScorer, child) } else { child };
                if place.root == Some(path) { child } else { Query::Embedded(path.clone(), Box::new(child), *aggregate) }
            }
            Query::Descendants(path, query) => {
                let child = self.in_scope(path.as_deref(), || self.node(query, Place { root: path.as_deref(), ..place }));
                Query::Descendants(path.clone(), Box::new(child))
            }
            Query::Labeled(Label::Clause(clause), query) => {
                let separator = if place.operator.is_empty() { "" } else { "." };
                let path = format!("{}{separator}compound.{clause}", place.operator);
                let node = self.node(query, Place { operator: &path, ..place });
                if self.operators { Query::wrapped(Wrapper::Operator(Some(path)), node) } else { node }
            }
            Query::Labeled(Label::Pattern(kind, field, text), expanded) => self.pattern(*kind, field, text, expanded, place),
            Query::Labeled(Label::Leaf(leaf), hits) if self.operators && matches!(hits.as_ref(), Query::Nearest(..)) => {
                self.vector_search(leaf, hits)
            }
            // Converted already.
            Query::Labeled(Label::Leaf(_) | Label::Wrapper(_) | Label::OrElse(..), _) => query.clone(),
            Query::Labeled(Label::Automaton, phrase) => {
                let (Query::Phrase(field, ..) | Query::Graph(field, _)) = phrase.as_ref() else {
                    return self.node(phrase, place);
                };
                let text = format!("TermAutomatonQuery(field={})", self.lucene_field(field));
                let automaton = phrase.as_ref().clone().leaf("SafeTermAutomatonQueryWrapper", None, text);
                // The readings of a graph that is no phrase are not shown.
                automaton.rewriting_to(matches!(phrase.as_ref(), Query::Phrase(..)).then(|| self.node(phrase, place)))
            }
        }
    }

    /// Adds the filter that a vector search runs with to what explain shows of it.
    fn vector_search(&self, leaf: &Leaf, hits: &Query) -> Query {
        let Query::Nearest(_, _, knn) = hits else {
            return hits.clone();
        };
        let filter = &knn.filter;
        if filter.is_some() {
            self.flag("queryOptimizer", false);
        }
        let mut args = leaf.args.clone().unwrap_or_default();
        let search = args.get_array_mut("query").ok().and_then(|queries| queries.first_mut()?.as_document_mut());
        let exact = search
            .filter(|search| search.get_str("type").is_ok_and(|kind| kind == EXACT))
            .and_then(|search| search.get_document_mut("args").ok());
        // `FieldExistsQuery.rewrite`: when every document of every segment, embedded and deleted
        // ones too, has the vector, the check matches all.
        let max_doc = self.engine.max_doc();
        let everyone = self.engine.roots(false) == max_doc && Query::Exists(knn.path.clone()).everywhere(self.engine).len() == max_doc;
        let exists = if everyone { Query::MatchAll } else { Query::MatchAll.leaf("FieldExistsQuery", None, String::new()) };
        let filter = match filter {
            Some(filter) => {
                Some(Query::Boolean(vec![(Occur::Filter, exists), (Occur::Filter, self.node(filter, Place::default()))]).rewrite())
            }
            None => Some(exists).filter(|_| exact.is_some() && !everyone),
        };
        // The reference evaluates this flag once the filter is converted.
        if exact.is_some() && !self.function_scored.get() {
            self.flag("enableExactVectorSearchBulkScoring", false);
        }
        let filter = filter.map(|filter| ("filter".to_owned(), filter.explain(&mut || None, None, true).into()));
        match exact {
            Some(exact) => exact.extend(filter),
            None if leaf.class == "WrappedKnnQuery" => args.extend(filter),
            None => {}
        }
        hits.clone().leaf(leaf.class, Some(args), leaf.text.clone())
    }

    /// `EmbeddedDocumentQueryFactory.parentFilter`: what selects the documents of a place in an
    /// index with embedded documents.
    fn every_document(&self, place: Place<'_>) -> Option<Query> {
        self.engine.has_embedded().then(|| self.place_filter(place))
    }

    fn place_filter(&self, place: Place<'_>) -> Query {
        place.root.map_or_else(|| self.meta("embeddedRoot", "T", Query::MatchAll), |root| self.meta("embeddedPath", root, Query::MatchAll))
    }

    fn meta(&self, field: &str, value: &str, query: Query) -> Query {
        query.leaf("TermQuery", Some(doc! {"path": field, "value": value}), format!("$meta/{field}:{value}"))
    }

    fn terms(&self, field: &FieldName, terms: &[String], query: &Query) -> Query {
        let (name, path) = (self.lucene_field(field), shown_path(field));
        if let [term] = terms {
            return query.clone().leaf("TermQuery", Some(doc! {"path": path, "value": term}), format!("{name}:{term}"));
        }
        let mut terms = terms.to_vec();
        terms.sort_unstable();
        let text: Vec<String> = terms.iter().map(|term| format!("{name}:{term}")).collect();
        query.clone().leaf("SynonymQuery", Some(doc! {"path": path, "values": terms}), format!("Synonym({})", text.join(" ")))
    }

    fn phrase(&self, field: &FieldName, positions: &[(u32, Vec<String>)], slop: u32, query: &Query) -> Query {
        let shown: Vec<String> = positions.iter().map(|(_, terms)| terms.join("|")).collect();
        let args = doc! {
            "path": shown_path(field),
            "query": format!("[{}]", shown.join(", ")),
            "slop": i32::try_from(slop).unwrap_or(i32::MAX),
        };
        let (class, text) = Engine::phrase_text(&self.lucene_field(field), positions, slop);
        query.clone().leaf(class, Some(args), text)
    }

    fn span(&self, span: &Span) -> String {
        let all = |spans: &[Span]| spans.iter().map(|span| self.span(span)).collect::<Vec<_>>().join(", ");
        match span {
            Span::Term(field, term) => format!("{}:{term}", self.lucene_field(field)),
            Span::Or(spans) => format!("spanOr([{}])", all(spans)),
            Span::Ordered(spans, slop) => format!("spanNear([{}], {slop}, true)", all(spans)),
            Span::Unordered(spans, slop) => format!("spanNear([{}], {slop}, false)", all(spans)),
            Span::First(span, end) => format!("spanFirst({}, {end})", self.span(span)),
            Span::Not(include, exclude) => format!("spanNot({}, {}, 0, 0)", self.span(include), self.span(exclude)),
            Span::Containing(big, little) => format!("SpanContaining({}, {})", self.span(big), self.span(little)),
            Span::Within(big, little) => format!("SpanWithin({}, {})", self.span(big), self.span(little)),
        }
    }

    /// A boolean query. One required clause next to exclusions is kept from bulk scoring in a
    /// `compound` (`CompoundQueryFactory.maybeForceDefaultBulkScorerForReqExcl`).
    fn boolean(&self, minimum: u32, clauses: &[(Occur, Query)], place: Place<'_>) -> Query {
        if clauses.is_empty() {
            return Query::no_docs("Query analysis produced no terms");
        }
        if let [(Occur::Must, join @ Query::Descendants(..)), (Occur::Must, Query::MatchAll)] = clauses {
            let filter = self.place_filter(place).constant();
            return Query::Boolean(vec![(Occur::Must, self.node(join, place)), (Occur::Must, filter)]);
        }
        let mut nodes: Vec<(Occur, Query)> = clauses.iter().map(|(occur, query)| (*occur, self.node(query, place))).collect();
        if clauses.iter().any(|(_, query)| matches!(query, Query::Labeled(Label::Clause(_), _)))
            && self.flag("disableBulkScorerQueryForCompoundReqExcl", true)
            && minimum == 0
            && let Some(required) = only_required(clauses)
            && let Some((_, node)) = nodes.get_mut(required)
        {
            *node = Query::wrapped(Wrapper::DisableBulkScorer, node.clone());
        }
        Query::at_least(minimum, nodes)
    }

    fn pattern(&self, kind: MultiTerm, field: &FieldName, text: &str, expanded: &Query, place: Place<'_>) -> Query {
        let name = self.lucene_field(field);
        let args = Some(doc! {"path": shown_path(field), "value": text});
        match kind {
            MultiTerm::Fuzzy(edits, _) => {
                let expansion = self.node(expanded, place);
                expanded.clone().leaf("FuzzyQuery", args, format!("{name}:{text}~{edits}")).rewriting_to(Some(expansion))
            }
            // Java shows the address of the automaton, which nothing can depend on.
            MultiTerm::Automaton(..) => multi_term("AutomatonQuery", None, format!("{name}:AutomatonQuery {{\n{text}}}"), expanded),
            MultiTerm::Range => multi_term(
                "TermRangeQuery",
                Some(doc! {"path": shown_path(field), "value": interval(text)}),
                format!("{name}:{text}"),
                expanded,
            ),
            MultiTerm::Prefix => multi_term("PrefixQuery", args, format!("{name}:{text}*"), expanded),
            MultiTerm::Regexp => multi_term("RegexQuery", args, format!("{name}:/{text}/"), expanded),
            MultiTerm::Wildcard => multi_term("WildcardQuery", args, format!("{name}:{text}"), expanded),
        }
    }

    /// Converts a query that runs on the documents embedded at `root`, or on root documents.
    fn in_scope<T>(&self, root: Option<&str>, convert: impl FnOnce() -> T) -> T {
        let outer = self.scope.replace(root.map(str::to_owned));
        let converted = convert();
        self.scope.replace(outer);
        converted
    }

    fn typed_field(&self, kind: &str, path: &str) -> String {
        self.scoped(format!("$type:{kind}/{path}"))
    }

    /// The name of a string or autocomplete field in Lucene, in the current scope.
    fn lucene_field(&self, field: &FieldName) -> String {
        self.scoped(crate::engine::unembedded_name(field))
    }

    /// The name of a field of the documents of the current scope (`FieldName` with the query's
    /// embedded root, as `getLuceneFieldNameForStringPath` takes it).
    fn scoped(&self, name: String) -> String {
        match self.scope.borrow().as_deref() {
            Some(root) => format!("$embedded:{}/{root}/{name}", root.len()),
            None => name,
        }
    }

    /// The values of a column that the field of `path` in the current scope holds: none when the
    /// mappings embed the path elsewhere, as no document of the scope has that field.
    fn column(&self, path: &str, multiple: bool) -> impl Iterator<Item = (DocId, Cow<'_, Value>)> {
        let here = self.engine.embedded_root(path) == self.scope.borrow().as_deref();
        self.engine.column(path, multiple).filter(move |_| here)
    }

    fn keyword(&self, kind: &str, path: &str, term: &[u8], query: &Query) -> Query {
        let text = java::term(term);
        let field = self.typed_field(kind, path);
        query.clone().leaf("TermQuery", Some(doc! {"path": path, "value": &text}), format!("{field}:{text}"))
    }
}

/// The position of the only required clause, when the other clauses all exclude.
/// Whether a query is the search of a `vectorSearch` operator, under its score options.
fn is_vector(query: &Query) -> bool {
    match query {
        Query::Boost(query, _) | Query::Constant(query) | Query::Function(query, _) => is_vector(query),
        Query::Labeled(Label::Leaf(leaf), hits) => leaf.class == "WrappedKnnQuery" && matches!(hits.as_ref(), Query::Nearest(..)),
        _ => false,
    }
}

/// How the `vectorSearch` operator of a query searched, if it has one.
pub fn knn(query: &Query) -> Option<&Knn> {
    match query {
        Query::Labeled(Label::Leaf(leaf), hits) if leaf.class == "WrappedKnnQuery" => match hits.as_ref() {
            Query::Nearest(_, _, knn) => Some(knn),
            _ => None,
        },
        Query::Boost(query, _) | Query::Constant(query) | Query::Function(query, _) | Query::Labeled(_, query) => knn(query),
        Query::Boolean(clauses) | Query::AtLeast(_, clauses) => clauses.iter().find_map(|(_, query)| knn(query)),
        _ => None,
    }
}

pub fn only_required(clauses: &[(Occur, Query)]) -> Option<usize> {
    let required = clauses.iter().position(|(occur, _)| matches!(occur, Occur::Must | Occur::Filter))?;
    let others = clauses.iter().enumerate().filter(|(position, _)| *position != required);
    (clauses.len() > 1 && others.into_iter().all(|(_, (occur, _))| *occur == Occur::MustNot)).then_some(required)
}

fn multi_term(class: &'static str, args: Option<Document>, text: String, query: &Query) -> Query {
    let leaf = query.clone().leaf(class, args, text);
    leaf.clone().rewriting_to(Some(Query::wrapped(Wrapper::Blended, leaf)))
}

fn should(queries: Vec<Query>) -> Query {
    Query::compose(queries, Occur::Should)
}

/// A range of terms as explain shows it, from how Lucene writes it.
fn interval(text: &str) -> String {
    text.replacen(" TO ", ", ", 1).replace('{', "(").replace('}', ")")
}

fn span_class(span: &Span) -> &'static str {
    match span {
        Span::Term(..) => "SpanTermQuery",
        Span::Or(_) => "SpanOrQuery",
        Span::Ordered(..) | Span::Unordered(..) => "SpanNearQuery",
        Span::First(..) => "SpanFirstQuery",
        Span::Not(..) => "SpanNotQuery",
        Span::Containing(..) => "SpanContainingQuery",
        Span::Within(..) => "SpanWithinQuery",
    }
}
