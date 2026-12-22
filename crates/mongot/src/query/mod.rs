//! `$search` queries: each operator is a serde type that builds an engine query.
//!
//! To add an operator, write a module with a type that derives `Deserialize` and implements
//! [`Operator`], and put it at its name in the `operators!` list.

mod autocomplete;
mod builder;
mod classic;
#[cfg(test)]
mod compare;
mod compound;
pub mod embedded;
mod graph;
mod more_like_this;
pub mod options;
mod phrase;
mod query_string;
mod regexp;
mod search;
mod span;
pub mod term;
mod text;
mod typed_equals;
mod typed_geo;
mod typed_near;
pub mod typed_range;
mod typed_value;
pub mod vector;
pub mod vector_filter;

use bson::{Bson, Document};
use serde::Deserialize;

use crate::analysis::Analyzer;
use crate::bsonx::{self, Context, ParseError, Parsed};
use crate::engine::{Engine, FieldName, IndexOptions, Occur, Query, max_clauses};
use crate::scoped;
use options::{NonEmpty, Path, Score};

/// A parsed operator.
pub trait Operator: std::fmt::Debug + Send + Sync {
    /// The query that finds and scores what the operator matches in `index`. The error is a
    /// query that the index cannot answer; its text is shown to the user.
    fn query(&self, index: &Engine) -> Result<Query, String>;

    /// What errors call the operator, if not by its name in a query (`Operator.Type`).
    fn kind(&self) -> Option<&'static str> {
        None
    }

    /// The paths the operator reads, or why it cannot be used on embedded documents.
    fn paths(&self) -> Result<Paths, String> {
        Ok(Paths::default())
    }

    /// Checks that the operator and those inside it fit the documents they are evaluated on:
    /// root documents, or those embedded at the path of the `returnScope`.
    fn validate(&self, _return_scope: Option<&str>) -> Result<(), String> {
        Ok(())
    }

    /// The operators inside this one.
    fn children(&self) -> Vec<&Nested> {
        Vec::new()
    }

    /// The number of results that it ends at, which all come in the first batch.
    fn limit(&self) -> Option<usize> {
        None
    }

    /// What a vector search looks for, to resolve a text into a vector.
    fn criteria(&mut self) -> Option<&mut vector::Criteria> {
        None
    }

    /// The documents the operators inside this one are evaluated on, if not the same as this one.
    fn join(&self) -> Option<Join<'_>> {
        None
    }
}

/// The paths an operator reads values from, and those its score option reads numbers from.
#[derive(Debug, Default)]
pub struct Paths {
    own: Vec<String>,
    score: Vec<String>,
}

impl Paths {
    fn new(own: impl IntoIterator<Item = String>, score: Option<&Score>) -> Self {
        let score = score.map(Score::paths).unwrap_or_default().into_iter().map(str::to_owned);
        Self { own: own.into_iter().collect(), score: score.collect() }
    }

    /// Every path, those of the score last (`Operators.getAdjacentChildPaths`).
    pub fn all(self) -> impl Iterator<Item = String> {
        self.own.into_iter().chain(self.score)
    }
}

/// How an operator moves between a document and the documents embedded in it.
pub enum Join<'a> {
    /// To the documents embedded at a path (`embeddedDocument`).
    Embedded(&'a str),
    /// To the ancestor at a path (`hasAncestor`).
    Ancestor(&'a str),
    /// To the root document (`hasRoot`).
    Root,
}

macro_rules! operators {
    ($($variant:ident($name:literal): $operator:ty,)*) => {
        /// An operator in a query document or inside another operator: the one key that names an
        /// operator selects it. The order is the one the reference lists them in.
        #[derive(Debug, Deserialize)]
        #[serde(rename = "$bsonx::OneKey")]
        pub enum Nested {
            $(#[serde(rename = $name)] $variant($operator),)*
        }

        const NAMES: &[&str] = &[$($name),*];

        impl Nested {
            fn parts(&self) -> (&'static str, &dyn Operator) {
                match self {
                    $(Self::$variant(operator) => ($name, operator),)*
                }
            }
        }
    };
}

operators! {
    Autocomplete("autocomplete"): autocomplete::Autocomplete,
    Compound("compound"): compound::Compound,
    EmbeddedDocument("embeddedDocument"): embedded::EmbeddedDocument,
    Equals("equals"): typed_equals::Equals,
    Exists("exists"): typed_near::Exists,
    GeoShape("geoShape"): typed_geo::GeoShape,
    GeoWithin("geoWithin"): typed_geo::GeoWithin,
    HasAncestor("hasAncestor"): embedded::HasAncestor,
    HasRoot("hasRoot"): embedded::HasRoot,
    In("in"): typed_equals::In,
    KnnBeta("knnBeta"): Top<vector::KnnBeta>,
    MoreLikeThis("moreLikeThis"): more_like_this::MoreLikeThis,
    Near("near"): typed_near::Near,
    Phrase("phrase"): phrase::Phrase,
    QueryString("queryString"): query_string::QueryString,
    Range("range"): typed_range::Range,
    Regex("regex"): term::Matching<true>,
    Search("search"): search::Search,
    Span("span"): span::Span,
    Term("term"): term::Term,
    Text("text"): text::Text,
    VectorSearch("vectorSearch"): Top<vector::VectorSearch>,
    Wildcard("wildcard"): term::Matching<false>,
}

/// An operator that is only allowed at the top of a query: `knnBeta` or `vectorSearch`.
#[derive(Debug)]
pub struct Top<T>(T);

/// Implements reading of [`Top`] operators; their fields are only read at the top of a query.
macro_rules! top_operators {
    ($($operator:ty: $name:literal,)*) => {$(
        impl<'de> Deserialize<'de> for Top<$operator> {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                if AT_TOP.take() {
                    return <$operator>::deserialize(deserializer).map(Self);
                }
                Err(serde::de::Error::custom(concat!($name, " is not allowed to be nested")))
            }
        }
    )*};
}

top_operators! {
    vector::KnnBeta: "knnBeta",
    vector::VectorSearch: "vectorSearch",
}

thread_local! {
    /// Set until the first operator of a query is read.
    static AT_TOP: std::cell::RefCell<bool> = const { std::cell::RefCell::new(false) };
    /// The path of the embedded documents that a query is built for, if it is not for root documents.
    static ROOT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Builds a query for the documents embedded at `root`, or for root documents.
pub fn in_scope<T>(root: Option<&str>, build: impl FnOnce() -> T) -> T {
    scoped::with(&ROOT, root.map(str::to_owned), build)
}

/// Whether the mappings put `path` in the documents that the query is built for: the reference
/// looks a path's mapping up in that scope only.
pub fn is_in_scope(index: &Engine, path: &str) -> bool {
    ROOT.with_borrow(|root| index.embedded_root(path) == root.as_deref())
}

/// `Engine::search_field` from the documents that the query is built for.
pub fn search_field(index: &Engine, field: &FieldName) -> Result<(Analyzer, IndexOptions), String> {
    ROOT.with_borrow(|root| index.search_field(field, root.as_deref()))
}

impl<T: Operator> Operator for Top<T> {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        self.0.query(index)
    }

    fn children(&self) -> Vec<&Nested> {
        self.0.children()
    }
}

impl Operator for Nested {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        self.parts().1.query(index)
    }

    fn paths(&self) -> Result<Paths, String> {
        self.parts().1.paths()
    }

    fn children(&self) -> Vec<&Nested> {
        self.parts().1.children()
    }

    fn validate(&self, return_scope: Option<&str>) -> Result<(), String> {
        self.fits(Scope { joins: 0, root: return_scope.map(|path| (path, "returnScope.path")) })
    }

    fn limit(&self) -> Option<usize> {
        if let Self::VectorSearch(Top(search)) = self { Some(search.criteria.limit) } else { None }
    }

    fn criteria(&mut self) -> Option<&mut vector::Criteria> {
        match self {
            Self::VectorSearch(Top(search)) => Some(&mut search.criteria),
            _ => None,
        }
    }
}

/// The paths that `paths` and a score option name.
fn paths_of(paths: &[Path], score: Option<&Score>) -> Result<Paths, String> {
    let named = paths.iter().map(|path| match path {
        Path::Field(field) => field.path.to_string(),
        Path::Wildcard(wildcard) => wildcard.0.clone(),
    });
    Ok(Paths::new(named, score))
}

/// Where an operator sits among embedded documents (`OperatorEmbeddedRootValidator`).
#[derive(Clone, Copy, Default)]
struct Scope<'a> {
    /// The number of `embeddedDocument`, `hasAncestor` and `hasRoot` operators around it.
    joins: u32,
    /// The path of the embedded documents it is evaluated on, and the option that set it.
    root: Option<(&'a str, &'static str)>,
}

impl Nested {
    fn fits(&self, scope: Scope<'_>) -> Result<(), String> {
        let (name, operator) = self.parts();
        let name = operator.kind().unwrap_or(name);
        let needs_root =
            || format!("{name} operator requires embeddedDocument.path, hasAncestor.ancestorPath, or returnScope.path to be set.");
        let not_allowed = |problem: String| problem.replace("embeddedDocs", "embeddedDocument operator");
        let inside = |path: &str, root: Option<(&str, _)>| root.is_none_or(|(root, _): (&str, &str)| is_child(path, root));
        let root = match (operator.join(), scope.root) {
            (Some(Join::Embedded(path)), _) => Some((path, "embeddedDocument.path")),
            (Some(Join::Ancestor(_) | Join::Root), None) => return Err(needs_root()),
            (Some(Join::Ancestor(path)), Some((root, source))) if !is_child(root, path) => {
                return Err(format!("hasAncestor.ancestorPath '{path}' must be a parent of {source} '{root}'"));
            }
            (Some(Join::Ancestor(path)), _) => Some((path, "hasAncestor.ancestorPath")),
            (Some(Join::Root), _) => None,
            (None, root) => root,
        };
        let joins = scope.joins + u32::from(operator.join().is_some());
        if joins >= 5 {
            return Err("Query must contain less than 4 occurrences of hasAncestor + hasRoot + embeddedDocuments.".into());
        }
        // The score of `hasAncestor` is read on the ancestor, every other one where the operator is.
        let score_root = if matches!(operator.join(), Some(Join::Ancestor(_))) { root } else { scope.root };
        let leaf = operator.join().is_none() && operator.children().is_empty();
        if scope.root.is_some() && (leaf || matches!(operator.join(), Some(Join::Embedded(_) | Join::Ancestor(_)))) {
            let paths = operator.paths()?;
            let checked = [("path", paths.own, scope.root), ("score path expression", paths.score, score_root)];
            for (what, paths, root) in checked {
                if let (Some(path), Some((root, source))) = (paths.iter().find(|path| !inside(path, root)), root) {
                    return Err(format!("{name} operator {what} '{path}' must be a descendant of {source} '{root}'"));
                }
            }
        }
        for child in operator.children() {
            match operator.join() {
                Some(Join::Embedded(_)) => drop(child.paths()?),
                Some(_) => drop(child.paths().map_err(not_allowed)?),
                None => {}
            }
            child.fits(Scope { joins, root })?;
        }
        Ok(())
    }
}

/// Whether `path` is below `parent`.
pub fn is_child(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent).is_some_and(|rest| rest.starts_with('.'))
}

/// The names of the operators, which are fields of a query document.
pub fn operator_names() -> &'static [&'static str] {
    NAMES
}

/// Whether a query document names an operator.
pub fn has_operator(query: &Document) -> bool {
    NAMES.iter().any(|name| query.contains_key(*name))
}

/// Parses the operator of a query document: the one key that names an operator.
pub fn parse_operator(context: &Context, query: &Document) -> Parsed<Box<dyn Operator>> {
    let names = NAMES.join(", ");
    match NAMES.iter().filter(|name| query.contains_key(**name)).count() {
        0 => Err(format!("Query should contain either an operator [{names}] or a collector [facet]")),
        1 if query.contains_key("facet") => Err("Top-level operator is not allowed to be used with collector".to_owned()),
        1 => Ok(()),
        _ => Err(format!("at most one of [{names}] may be present")),
    }
    .map_err(ParseError::plain)?;
    let at_top = query.contains_key("knnBeta") || query.contains_key("vectorSearch");
    let operator: Nested = scoped::with(&AT_TOP, at_top, || bsonx::with_value(context, &Bson::Document(query.clone())))?;
    Ok(Box::new(operator))
}

/// Any of the queries that `single` builds for each query string on each field the paths name
/// (`StringPathQuery.resolveAndProduct`), with the `score` option applied.
fn disjunction(
    index: &Engine,
    score: Option<&Score>,
    paths: &[Path],
    queries: &[NonEmpty],
    single: impl Fn(&FieldName, &str) -> Result<Option<Query>, String>,
) -> Result<Query, String> {
    let fields = ROOT.with_borrow(|root| Path::resolve(paths, index, root.as_deref()));
    let mut found = Vec::new();
    for NonEmpty(text) in queries {
        for field in &fields {
            let Some(query) = single(field, text)? else { continue };
            // Checked here too, so that a product of many paths and texts does not fill the memory.
            query.count_leaves(max_clauses())?;
            found.push(query);
            if found.len() > max_clauses() {
                return Err(Query::too_many_clauses(max_clauses()));
            }
        }
    }
    Score::apply(score, index, Query::compose(found, Occur::Should))
}

#[cfg(test)]
mod tests {
    use bson::{Bson, doc};

    use super::*;

    fn movies() -> Engine {
        let title = doc! {"type": "string", "multi": {"keyword": {"type": "string", "analyzer": "lucene.keyword"}}};
        let fields = doc! {"title": title, "plot": {"type": "string"}, "tagline": {"type": "string", "indexOptions": "docs"}, "year": {"type": "number"}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        engine.upsert(&doc! {"_id": 1, "title": "The Godfather", "tagline": "An offer you cannot refuse", "year": 1972});
        engine.upsert(&doc! {"_id": 2, "title": "The Godfather Part II", "plot": "The early life of Vito Corleone"});
        engine.upsert(&doc! {"_id": 3, "title": ["Red Heat", "Heat Wave"], "plot": "A group of robbers feel the heat"});
        engine.upsert(&doc! {"_id": 4, "title": "The Dark Knight"});
        engine
    }

    /// The `_id`s the query matches, or the error text.
    fn run(query: Document) -> Result<Vec<i32>, String> {
        let engine = movies();
        let operator = parse_operator(&Context::root(), &query).map_err(|e| e.to_string())?;
        operator.validate(None)?;
        let hits = operator.query(&engine)?.run(&engine);
        let ids = hits.iter().filter_map(|(doc, _)| engine.id_of(*doc).as_ref().and_then(Bson::as_i32));
        Ok(ids.collect())
    }

    #[rstest::rstest]
    #[case(doc! {"text": {"path": "title", "query": "godfather heat"}}, &[1, 2, 3])]
    #[case(doc! {"text": {"path": "title", "query": "godfather the", "matchCriteria": "all"}}, &[1, 2])]
    #[case(doc! {"text": {"path": {"wildcard": "*"}, "query": ["heat", "vito"]}}, &[2, 3])]
    #[case(doc! {"text": {"path": {"value": "title", "multi": "keyword"}, "query": "The Dark Knight"}}, &[4])]
    #[case(doc! {"text": {"path": "title", "query": "godfathr", "fuzzy": {"maxEdits": 1}}}, &[1, 2])]
    #[case(doc! {"text": {"path": "title", "query": "hoat", "fuzzy": {"prefixLength": 2}}}, &[])]
    #[case(doc! {"text": {"path": "title", "query": "godfather", "score": {"boost": {"path": "year", "undefined": 0}}}}, &[1, 2])]
    #[case(doc! {"phrase": {"path": "title", "query": "godfather the", "slop": 2}}, &[1, 2])]
    #[case(doc! {"phrase": {"path": "title", "query": "the knight"}}, &[])]
    #[case(doc! {"phrase": {"path": "tagline", "query": "refuse"}}, &[1])]
    #[case(doc! {"search": {"path": "title", "query": "the godf", "phrase": {"prefix": true}}}, &[1, 2])]
    #[case(doc! {"queryString": {"defaultPath": "title", "query": "godfather AND part"}}, &[2])]
    #[case(doc! {"queryString": {"defaultPath": "title", "query": "godfather NOT part"}}, &[1])]
    #[case(doc! {"queryString": {"defaultPath": "title", "query": "(plot:heat OR \"dark knight\") title:kni*"}}, &[3, 4])]
    #[case(doc! {"queryString": {"defaultPath": "title", "query": "title:/god.*/ title:[a TO e] wavee~1"}}, &[1, 2, 3, 4])]
    #[case(doc! {"queryString": {"defaultPath": "title", "query": "*:*"}}, &[1, 2, 3, 4])]
    #[case(doc! {"moreLikeThis": {"like": [{"title": "Godfather Wave"}]}}, &[1, 2])]
    // A value that looks like Extended JSON is a document, which is not searched for.
    #[case(doc! {"moreLikeThis": {"like": [{"title": "Godfather Wave", "x": {"$date": "not a date"}}]}}, &[1, 2])]
    #[case(doc! {"compound": {"must": [{"text": {"path": "title", "query": "godfather"}}], "mustNot": {"text": {"path": "title", "query": "part"}}}}, &[1])]
    #[case(doc! {"compound": {"mustNot": [{"text": {"path": "title", "query": "godfather"}}]}}, &[3, 4])]
    #[case(doc! {"compound": {"should": [{"text": {"path": "title", "query": "the"}}, {"text": {"path": "title", "query": "dark"}}, {"exists": {"path": "year"}}], "minimumShouldMatch": 2}}, &[1, 4])]
    #[case(doc! {"term": {"path": "title", "query": "GOD", "prefix": true}}, &[1, 2])]
    #[case(doc! {"wildcard": {"path": {"value": "title", "multi": "keyword"}, "query": "The ?ark*"}}, &[4])]
    #[case(doc! {"regex": {"path": "title", "query": "h(ea|arle)[tm]", "allowAnalyzedField": true}}, &[3])]
    fn operators_match(#[case] query: Document, #[case] ids: &[i32]) {
        assert_eq!(run(query), Ok(ids.to_vec()));
    }

    /// Schools with teachers, and classes per teacher, as embedded documents.
    fn schools(query: Document) -> Vec<(i32, f32)> {
        let classes = doc! {"type": "embeddedDocuments", "fields": {"subject": {"type": "string"}}};
        let teachers =
            doc! {"type": "embeddedDocuments", "fields": {"first": {"type": "string"}, "last": {"type": "string"}, "classes": classes}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": {"school": {"type": "string"}, "teachers": teachers}}});
        engine.upsert(&doc! {"_id": 1, "school": "north", "teachers": [{"first": "John", "last": "Smith", "classes": [{"subject": "math"}]}, {"first": "Jane", "last": "Doe"}]});
        engine.upsert(&doc! {"_id": 2, "school": "south", "teachers": [{"first": "John", "last": "Doe"}, {"first": "John", "last": "Roe", "classes": {"subject": "art"}}]});
        let operator = parse_operator(&Context::root(), &query).unwrap();
        let hits = operator.query(&engine).unwrap().run(&engine);
        hits.iter().filter_map(|(doc, score)| Some((engine.id_of(*doc)?.as_i32()?, *score))).collect()
    }

    fn teachers(operator: Document, score: Document) -> Document {
        doc! {"embeddedDocument": {"path": "teachers", "operator": operator, "score": score}}
    }

    #[test]
    fn an_embedded_document_matches_as_a_whole_and_the_root_does_not_see_its_fields() {
        let john_doe = doc! {"compound": {"must": [{"text": {"path": "teachers.first", "query": "john"}}, {"text": {"path": "teachers.last", "query": "doe"}}]}};
        assert!(schools(john_doe.clone()).is_empty());
        let ids: Vec<i32> = schools(teachers(john_doe, doc! {"embedded": {}})).iter().map(|hit| hit.0).collect();
        assert_eq!(ids, [2]);
    }

    #[rstest::rstest]
    #[case("sum", &[(1, 2.0), (2, 2.0)])]
    #[case("mean", &[(1, 1.0), (2, 1.0)])]
    #[case("maximum", &[(1, 1.0), (2, 1.0)])]
    fn the_scores_of_embedded_documents_combine_per_parent(#[case] aggregate: &str, #[case] scores: &[(i32, f32)]) {
        let exists = doc! {"exists": {"path": "teachers.first"}};
        assert_eq!(schools(teachers(exists, doc! {"embedded": {"aggregate": aggregate}})), scores);
    }

    #[test]
    fn embedded_documents_reach_their_root_and_ancestors_and_nested_ones_reach_the_root() {
        let north = doc! {"hasRoot": {"operator": {"text": {"path": "school", "query": "north"}}}};
        let ids = |query| schools(query).iter().map(|hit| hit.0).collect::<Vec<i32>>();
        assert_eq!(ids(teachers(north, doc! {"embedded": {}})), [1]);
        let roe = doc! {"hasAncestor": {"ancestorPath": "teachers", "operator": {"text": {"path": "teachers.last", "query": "roe"}}}};
        assert_eq!(ids(doc! {"embeddedDocument": {"path": "teachers.classes", "operator": roe}}), [2]);
    }

    #[rstest::rstest]
    #[case(doc! {"text": "godfather"}, "\"text\" must be a document")]
    #[case(doc! {"text": {"query": "x"}}, "\"text.path\" is required")]
    #[case(doc! {"text": {"path": "title", "query": ["a", ""]}}, "\"text.query[1]\" cannot be empty")]
    #[case(doc! {"text": {"path": "title", "query": []}}, "\"text.query\" cannot be empty")]
    #[case(doc! {"text": {"path": "title", "query": 5}}, "\"text.query\" must be a string")]
    #[case(doc! {"text": {"path": ["title", 5], "query": "x"}}, "\"text.path[1]\" must be a document or string")]
    #[case(doc! {"text": {"path": {"wildcard": "t**"}, "query": "x"}}, "\"text.path.wildcard\" cannot contain more than 1 \"*\" next to each other")]
    #[case(doc! {"text": {"path": {"wildcard": "t*", "multi": "m"}, "query": "x"}}, "\"text.path\" multi cannot be defined along with wildcard")]
    #[case(doc! {"text": {"path": {"multi": "keyword"}, "query": "x"}}, "\"text.path.value\" is required")]
    #[case(doc! {"text": {"path": {"value": "title", "multi": "nope"}, "query": "x"}}, "title (multi: nope) not found in index: default")]
    #[case(doc! {"text": {"path": "a", "query": "a", "fuzzy": {}, "synonyms": "s"}}, "\"text\" at most one of [fuzzy, synonyms] may be present")]
    #[case(doc! {"text": {"path": "a", "query": "a", "fuzzy": {"maxEdits": 3}}}, "\"text.fuzzy.maxEdits\" must be either 1 or 2")]
    #[case(doc! {"text": {"path": "a", "query": "a", "fuzzy": {"maxExpansions": 0}}}, "\"text.fuzzy.maxExpansions\" must be within bounds [1..1000]")]
    #[case(doc! {"text": {"path": "a", "query": "a", "matchCriteria": "x"}}, "\"text.matchCriteria\" must be one of [all, any]")]
    #[case(doc! {"text": {"path": "a", "query": "a", "score": {"dismax": {}}}}, "\"text.score\" one of [boost, constant, function] must be present")]
    #[case(doc! {"text": {"path": "a", "query": "a", "synonyms": "nope"}}, "unknown synonym mapping name \"nope\"")]
    #[case(doc! {"text": {"path": "a", "query": "a", "zz": 1, "aa": 2}}, "\"text\" unrecognized fields [\"aa\", \"zz\"]. Expected fields are: fuzzy, matchCriteria, path, query, score, synonyms")]
    #[case(doc! {"phrase": {"path": "tagline", "query": "cannot refuse"}}, "field tagline not indexed as string with indexOptions=offset or indexOptions=positions, which is required for phrase operator queries")]
    #[case(doc! {"search": {"path": {"wildcard": "t*"}, "query": "x"}}, "\"search\" cannot have wildcards in path definition for this operator")]
    #[case(doc! {"search": {"path": "a", "query": "a", "phrase": {"maxExpansions": 5}}}, "\"search.phrase\" maxExpansions can only be present with prefix: true")]
    #[case(doc! {"search": {"path": "a", "query": "a", "phrase": {"slop": 101}}}, "\"search.phrase.slop\" must be within bounds [0..100]")]
    #[case(doc! {"queryString": {"defaultPath": "title", "query": "$meta:x"}}, "Cannot parse '$meta:x': field $meta cannot begin with $")]
    #[case(doc! {"queryString": {"defaultPath": "title", "query": "title:/[/"}}, "Cannot parse 'title:/[/': '[' is not a valid regular expression")]
    #[case(doc! {"moreLikeThis": {"like": [5]}}, "\"moreLikeThis.like[0]\" must be a document")]
    #[case(doc! {}, "Query should contain either an operator [autocomplete, compound, embeddedDocument, equals, exists, geoShape, geoWithin, hasAncestor, hasRoot, in, knnBeta, moreLikeThis, near, phrase, queryString, range, regex, search, span, term, text, vectorSearch, wildcard] or a collector [facet]")]
    #[case(doc! {"compound": {"must": [{"compound": {"should": [{"text": {"path": "title", "query": ""}}]}}]}}, "\"compound.must[0].compound.should[0].text.query\" cannot be empty")]
    #[case(doc! {"compound": {"filter": [], "must": []}}, "\"compound\" must have at least one clause")]
    #[case(doc! {"compound": {"filter": {"exists": {"path": "a"}}, "minimumShouldMatch": 1}}, "\"compound\" should clause must not be empty when using minimumShouldMatch")]
    #[case(doc! {"compound": {"should": [{"exists": {"path": "a"}}], "score": {"dismax": {"tieBreakerScore": 1.5}}}}, "\"compound.score.dismax.tieBreakerScore\" must be within bounds [0.0..1.0]")]
    #[case(doc! {"compound": {"should": [{"knnBeta": {}}]}}, "\"compound.should[0].knnBeta\" knnBeta is not allowed to be nested")]
    #[case(doc! {"embeddedDocument": {"path": "cast", "operator": {"text": {"path": "title", "query": "x"}}}}, "\"embeddedDocument\" title is not a subfield of cast")]
    #[case(doc! {"embeddedDocument": {"path": "cast", "operator": {"hasRoot": {"operator": {"exists": {"path": "title"}}, "score": {"boost": {"path": "year"}}}}}}, "\"embeddedDocument\" year is not a subfield of cast")]
    #[case(doc! {"embeddedDocument": {"path": "cast", "operator": {"moreLikeThis": {"like": {"a": "b"}}}}}, "Operator: moreLikeThis not allowed in embeddedDocs")]
    #[case(doc! {"embeddedDocument": {"path": "title", "operator": {"exists": {"path": "title.x"}}}}, "embeddedDocument requires path 'title' to be indexed as 'embeddedDocuments'")]
    #[case(doc! {"hasRoot": {"operator": {"exists": {"path": "title"}}}}, "hasRoot operator requires embeddedDocument.path, hasAncestor.ancestorPath, or returnScope.path to be set.")]
    #[case(doc! {"embeddedDocument": {"path": "a.b", "operator": {"hasAncestor": {"ancestorPath": "a", "operator": {"exists": {"path": "x"}}}}}}, "exists operator path 'x' must be a descendant of hasAncestor.ancestorPath 'a'")]
    #[case(doc! {"term": {"path": "title", "query": "x", "prefix": true, "regex": true}}, "\"term\" only one of [fuzzy, prefix, regex, wildcard] may be present")]
    #[case(doc! {"wildcard": {"path": "title", "query": "god*"}}, "Field title is analyzed. Use a keyword analyzed field or set allowAnalyzedField to true.")]
    fn invalid_queries_are_rejected_with_the_reference_text(#[case] query: Document, #[case] error: &str) {
        assert_eq!(run(query), Err(error.to_owned()));
    }

    /// The number of hits, or the error text, on one document whose field `d` keeps no positions.
    fn run_on_docs(query: &Document) -> Result<usize, String> {
        let docs = doc! {"type": "string", "indexOptions": "docs"};
        let fields = doc! {"d": docs.clone(), "empty": docs, "s": {"type": "string"}, "t": {"type": "string"}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        engine.upsert(&doc! {"_id": 1, "d": "a b", "s": "a b", "t": "a b"});
        let operator = parse_operator(&Context::root(), query).map_err(|e| e.to_string())?;
        Ok(operator.query(&engine)?.run(&engine).len())
    }

    // Checked against the reference: a path's mapping counts only in the documents it embeds.
    #[rstest::rstest]
    #[case::a_multi_from_root_documents(
        doc! {"text": {"path": {"value": "e.s", "multi": "k"}, "query": "cat"}}, Err("e.s (multi: k) not found in index: default")
    )]
    #[case::autocomplete_from_root_documents(
        doc! {"autocomplete": {"path": "e.s", "query": "ca"}}, Err("autocomplete index field definition not present at path e.s")
    )]
    #[case::text_from_root_documents(doc! {"text": {"path": "e.s", "query": "cat"}}, Ok(0))]
    #[case::autocomplete_from_its_documents(
        doc! {"embeddedDocument": {"path": "e", "operator": {"autocomplete": {"path": "e.s", "query": "ca"}}}}, Ok(1)
    )]
    fn a_path_is_mapped_only_for_the_documents_that_embed_it(#[case] query: Document, #[case] expected: Result<usize, &str>) {
        let string = doc! {"type": "string", "multi": {"k": {"type": "string", "analyzer": "lucene.keyword"}}};
        let fields = doc! {"e": {"type": "embeddedDocuments", "fields": {"s": [string, {"type": "autocomplete"}]}}};
        let mut engine = Engine::new("default", &doc! {"mappings": {"fields": fields}});
        engine.upsert(&doc! {"_id": 1, "e": [{"s": "cat"}]});
        let run =
            || Ok::<_, String>(parse_operator(&Context::root(), &query).map_err(|e| e.to_string())?.query(&engine)?.run(&engine).len());
        assert_eq!(run(), expected.map_err(str::to_owned));
    }

    fn word(path: &str, text: &str) -> Document {
        doc! {"term": {"path": path, "query": text}}
    }

    // Checked against the reference.
    #[rstest::rstest]
    #[case::no_positions(
        doc! {"span": word("d", "a")}, Err("field \"$type:string/d\" was indexed without position data; cannot run SpanTermQuery (term=a)")
    )]
    #[case::no_positions_and_no_such_term(doc! {"span": word("d", "z")}, Ok(0))]
    #[case::near_nothing(doc! {"span": {"near": {"clauses": [word("s", "a")]}}}, Err("Less than 2 subSpans.size():1"))]
    #[case::two_fields(doc! {"span": {"or": {"clauses": [word("s", "a"), word("t", "z")]}}}, Err("Clauses must have same field."))]
    #[case::two_paths(doc! {"span": {"term": {"path": ["s", "t"], "query": "a"}}}, Err("Clauses must have same field."))]
    #[case::contained_in_another_field(
        doc! {"span": {"contains": {"big": word("s", "a"), "little": word("t", "a"), "spanToReturn": "inner"}}},
        Err("big and little not same field")
    )]
    #[case::a_phrase_without_positions(
        doc! {"queryString": {"defaultPath": "d", "query": "\"a b\""}},
        Err("field \"$type:string/d\" was indexed without position data; cannot run PhraseQuery (phrase=$type:string/d:\"a b\")")
    )]
    #[case::a_phrase_without_positions_and_without_terms(doc! {"queryString": {"defaultPath": "empty", "query": "\"a b\""}}, Ok(0))]
    #[case::a_phrase_of_one_word(doc! {"queryString": {"defaultPath": "d", "query": "\"a\""}}, Ok(1))]
    fn lucene_refuses_to_read_positions(#[case] query: Document, #[case] expected: Result<usize, &str>) {
        assert_eq!(run_on_docs(&query), expected.map_err(str::to_owned));
    }

    #[rstest::rstest]
    #[case(doc! {"term": {"path": "d", "query": "a", "prefix": true}}, "term_prefix operator path 'd' must be a descendant of returnScope.path 'e'")]
    #[case(doc! {"span": {"first": {"operator": word("d", "a")}}}, "spanFirst operator path 'd' must be a descendant of returnScope.path 'e'")]
    fn errors_name_the_kind_of_operator(#[case] query: Document, #[case] expected: &str) {
        let operator = parse_operator(&Context::root(), &query).unwrap();
        assert_eq!(operator.validate(Some("e")), Err(expected.to_owned()));
    }
}
