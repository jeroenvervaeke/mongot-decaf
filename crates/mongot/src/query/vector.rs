//! The query of a `vectorSearch` command (`index/query/VectorSearchQuery.java`), and the checks
//! of it against an index (`index/lucene/query/VectorSearchQueryFactory.java`).

use std::collections::HashSet;

use bson::{Bson, Document, doc};
use heck::{ToLowerCamelCase, ToShoutySnakeCase};
use serde::Deserialize;

use super::options::Score;
use super::typed_value::{FieldPath, field_paths};
use super::vector_filter::Clause;
use super::{Nested, Operator, Paths};
use crate::bsonx::{self, Context, OneOrMore, Raw};
use crate::definition::{Bounded, NonEmpty, NonEmptyList, Positive, Quantization, VectorSimilarity};
use crate::engine::vector::{Field as VectorField, Search, Vector};
use crate::engine::{self, Approximate, Engine, Knn, Label, Matches, Query};
use crate::java;

/// The class of an exact search, which starts its text.
pub const EXACT: &str = "ExactVectorSearchQuery";

/// Declares the fields of a vector query around those that the command and the operator of
/// `$search` share, in the order the reference reads them, and how to check them.
macro_rules! vector_fields {
    ($(#[$meta:meta])* $name:ident { $($field:ident: $type:ty,)* } filter: $filter:ty) => {
        $(#[$meta])*
        #[derive(Debug, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct $name {
            $($field: $type,)*
            #[serde(default)]
            exact: bool,
            num_candidates: Option<Bounded<1, 10000>>,
            limit: Positive,
            query_vector: Option<QueryVector>,
            query: Option<Raw>,
            model: Option<String>,
            filter: Option<$filter>,
            parent_filter: Option<$filter>,
            explain_options: Option<ExplainOptions>,
            #[serde(default)]
            return_stored_source: bool,
            nested_options: Option<NestedOptions>,
        }

        impl $name {
            /// The search of the fields, and the filters.
            fn check(self, path: String) -> Result<(Criteria, Vec<(&'static str, $filter)>), String> {
                let criteria = Criteria::new(path, self.exact, self.num_candidates, self.limit, self.query_vector, (self.query, self.model))?;
                let average = match self.nested_options.map(|options| options.score_mode) {
                    Some(Some(mode)) if mode != "max" && mode != "avg" => {
                        return Err(format!("scoreMode: \"{mode}\" is not supported. Accepted values are \"max\" or \"avg\""));
                    }
                    mode => mode.map(|mode| mode.as_deref() == Some("avg")),
                };
                let ids = |options: ExplainOptions| options.trace_document_ids.map(|ids| ids.0.into_iter().map(|Raw(id)| id).collect());
                let trace = self.explain_options.map(|options| ids(options).unwrap_or_default());
                let filters = [("filter", self.filter), ("parentFilter", self.parent_filter)];
                let filters = filters.into_iter().filter_map(|(name, filter)| Some((name, filter?))).collect();
                Ok((Criteria { average, trace, return_stored_source: self.return_stored_source, ..criteria }, filters))
            }
        }
    };
}

vector_fields!(
    /// The fields of the command that belong to the query. Other fields of the command are
    /// ignored.
    CommandFields { index: NonEmpty, path: String, index_namespace: Option<Raw>, } filter: Raw
);
vector_fields!(
    OperatorFields { score: Option<Score>, path: OneOrMore<FieldPath>, } filter: Nested
);

const COMMAND_FIELDS: &str = "index path exact numCandidates limit queryVector query model filter parentFilter explainOptions \
    returnStoredSource nestedOptions indexNamespace";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExplainOptions {
    trace_document_ids: Option<NonEmptyList<Raw>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NestedOptions {
    score_mode: Option<String>,
}

/// A vector, or why its elements are none. The reference reports that without a path.
#[derive(Debug, Deserialize)]
#[serde(try_from = "Raw")]
struct QueryVector(Result<Vector, String>);

impl TryFrom<Raw> for QueryVector {
    type Error = String;

    fn try_from(Raw(value): Raw) -> Result<Self, String> {
        Ok(Self(Vector::read(&value).ok_or("Unexpected type found when parsing vector")?))
    }
}

/// What to search for, valid on its own (`VectorSearchCriteria`).
#[derive(Debug)]
pub struct Criteria {
    pub path: String,
    pub limit: usize,
    /// `None` for an exact search; an approximate one may leave the number to the index.
    pub candidates: Option<Option<usize>>,
    pub vector: Vector,
    /// The text to search with and the model to embed it with, in place of a vector. It has to
    /// be resolved into `vector` before the query runs.
    pub text: Option<(String, Option<String>)>,
    /// `nestedOptions.scoreMode` is `avg`; `None` without `nestedOptions`.
    pub average: Option<bool>,
    /// The ids to trace; `None` without `explainOptions`.
    pub trace: Option<Vec<Bson>>,
    pub return_stored_source: bool,
}

/// The query of a `vectorSearch` command.
#[derive(Debug)]
pub struct VectorQuery {
    pub index: String,
    pub criteria: Criteria,
    filters: Vec<Clause>,
    pub has_index_namespace: bool,
}

/// The vector to search with and where to search it.
pub struct Target {
    pub field: usize,
    pub vector: Vector,
    pub candidates: Option<usize>,
    /// The documents to search among; all of them without a filter.
    pub filter: Option<Query>,
}

impl Target {
    /// The query as explain shows it in the reference's Lucene terms, with `millis` as the time it
    /// took if it ran, and `found` as the number of documents it found if that is known.
    pub fn plan(&self, field: &VectorField, millis: Option<f64>, found: Option<usize>) -> Document {
        let node = |kind: &str, args: Document, millis: Option<f64>| {
            let mut node = doc! {"type": kind, "args": args};
            let stats =
                |millis| doc! {"context": {"millisElapsed": millis}, "match": {"millisElapsed": 0.0}, "score": {"millisElapsed": 0.0}};
            node.extend(millis.map(|millis| ("stats".to_owned(), stats(millis).into())));
            node
        };
        let (inner, lucene_field) = (millis.map(|_| 0.0), self.lucene_field(field));
        let queries = match self.candidates {
            Some(candidates) => {
                let is_float = matches!(self.vector, Vector::Float(_));
                let knn = if is_float { "InstrumentableKnnFloatVectorQuery" } else { "InstrumentableKnnByteVectorQuery" };
                // Lucene rewrites a search that found nothing to `MatchNoDocsQuery`.
                let rewritten = if found == Some(0) { "MatchNoDocsQuery" } else { "DocAndScoreQuery" };
                let collected = node("WrappedKnnQuery", doc! {"query": [node(rewritten, doc! {}, inner)]}, inner);
                vec![node(knn, doc! {"field": lucene_field, "k": i32::try_from(candidates).unwrap_or(i32::MAX)}, inner), collected]
            }
            None => {
                let similarity = format!("{:?}", field.similarity).to_lower_camel_case();
                vec![node("ExactVectorSearchQuery", doc! {"field": lucene_field, "similarityFunction": similarity}, inner)]
            }
        };
        node("WrappedKnnQuery", doc! {"query": queries}, millis)
    }

    fn lucene_field(&self, field: &VectorField) -> String {
        let kind = match (&self.vector, field.quantization) {
            (Vector::Float(_) | Vector::Float16(_), Quantization::None) => "knnVector",
            (Vector::Float(_) | Vector::Float16(_), Quantization::Scalar) => "knnF32Q7",
            (Vector::Float(_) | Vector::Float16(_), Quantization::Binary) => "knnF32Q1",
            (Vector::Int8(_), Quantization::Binary) => "knnByteQ1",
            (Vector::Int8(_), _) => "knnByte",
            (Vector::Bit(_), _) => "knnBit",
        };
        format!("$type:{kind}/{}", field.path)
    }

    /// What score details say of a hit: the query of an exact search, or that the hit is among the
    /// `found` ones of an approximate search.
    fn text(&self, index: &Engine, field: &VectorField, found: &Matches) -> String {
        if self.candidates.is_some() {
            let (doc, score) = found.iter().min_by_key(|(doc, _)| *doc).copied().unwrap_or_default();
            let best = found.first().map_or(0.0, |(_, score)| *score);
            let (base, own) = index.lucene_doc(doc);
            let doc = base + own;
            return format!("DocAndScoreQuery[{doc},...][{},...],{}", java::number(score), java::number(best));
        }
        let start = |values: &[String]| format!("[{},...]", values.join(", "));
        let vector = match &self.vector {
            Vector::Float(values) => start(&values.iter().take(2).map(|value| java::number(*value)).collect::<Vec<_>>()),
            Vector::Int8(values) => start(&values.iter().take(2).map(ToString::to_string).collect::<Vec<_>>()),
            Vector::Bit(bytes) | Vector::Float16(bytes) => {
                start(&bytes.iter().take(2).map(|byte| byte.cast_signed().to_string()).collect::<Vec<_>>())
            }
        };
        format!("{EXACT}:{}{vector}", self.lucene_field(field))
    }
}

impl Criteria {
    fn new(
        path: String,
        exact: bool,
        candidates: Option<Bounded<1, 10000>>,
        limit: Positive,
        vector: Option<QueryVector>,
        input: (Option<Raw>, Option<String>),
    ) -> Result<Self, String> {
        let limit = usize::try_from(limit.0).unwrap_or_default();
        let candidates = candidates.map(|Bounded(count)| usize::try_from(count).unwrap_or_default());
        match candidates {
            Some(_) if exact => return Err("\"numCandidates\" must be omitted when \"exact\" is set to true".to_owned()),
            Some(candidates) if limit > candidates => return Err("limit should be less than or equal to numCandidates".to_owned()),
            None if !exact && limit > 10_000 => return Err("limit cannot exceed 10000".to_owned()),
            _ => {}
        }
        // `VectorSearchQueryInput.fromBson`
        let text = match input {
            (None, Some(_)) => {
                return Err("model can only be specified when using 'query' for auto-embedding, not with 'queryVector'".to_owned());
            }
            (None, None) => None,
            (Some(Raw(Bson::String(text))), model) => Some((text, model)),
            (Some(Raw(Bson::Document(input))), model) => Some((input.get_str("text").unwrap_or_default().to_owned(), model)),
            (Some(Raw(other)), _) => {
                let kind = format!("{:?}", other.element_type()).to_shouty_snake_case();
                return Err(format!("query must be a string or document, but got {kind}"));
            }
        };
        let vector = match (vector, &text) {
            (Some(QueryVector(vector)), None) => vector?,
            (None, Some(_)) => Vector::Float(Vec::new()),
            _ => return Err("Exactly one and only one of query and queryVector can be present".to_owned()),
        };
        if let Vector::Float(values) = &vector
            && let Some(position) = values.iter().position(|value| !value.is_finite())
        {
            return Err(format!(
                "'queryVector' contains a non-finite value (Infinity or NaN) at position [{position}]. All values in \"queryVector\" must be finite."
            ));
        }
        let candidates = (!exact).then_some(candidates);
        Ok(Self { path, limit, candidates, vector, text, average: None, trace: None, return_stored_source: false })
    }

    /// Checks the search against the index, in the order of the reference, and resolves what
    /// the index decides: the field, the normalized vector and the number of candidates.
    /// `not_indexed` is the error for a path without vectors.
    fn target(&self, index: &Engine, not_indexed: String, filters: impl FnOnce() -> Result<Vec<Query>, String>) -> Result<Target, String> {
        let (field_index, field) =
            index.vectors.schema.fields.iter().enumerate().find(|(_, field)| field.path == self.path).ok_or(not_indexed)?;
        if field.dimensions != self.vector.dimensions() {
            return Err(format!(
                "vector field is indexed with {} dimensions but queried with {}",
                field.dimensions,
                self.vector.dimensions()
            ));
        }
        let filter = every(filters()?);
        let vector = self.vector.clone();
        match (&vector, field.similarity) {
            (vector, VectorSimilarity::Cosine) if vector.is_zero() => {
                return Err("Cosine similarity cannot be calculated against a zero vector.".to_owned());
            }
            (Vector::Bit(_), VectorSimilarity::DotProduct | VectorSimilarity::Cosine) => {
                let similarity = format!("{:?}", field.similarity).to_shouty_snake_case();
                return Err(format!(
                    "Binary vectors can only be used with fields indexed with Euclidean similarity but indexed similarity is {similarity}"
                ));
            }
            (Vector::Float16(_), _) => return Err("float16 query vectors are not supported by the Lucene engine".to_owned()),
            _ => {}
        }
        // `ApproximateVectorSearchCriteria.resolveNumCandidates`
        let ratio = if field.quantization == Quantization::Binary && !matches!(vector, Vector::Bit(_)) { 16 } else { 8 };
        let candidates = self.candidates.map(|given| given.unwrap_or_else(|| (ratio * self.limit).clamp(100, 10_000)));
        Ok(Target { field: field_index, vector, candidates, filter })
    }
}

impl VectorQuery {
    /// Reads the query from the command. The error is the reference's text.
    pub fn parse(command: &Document) -> Result<Self, String> {
        let known = command.iter().filter(|(key, _)| COMMAND_FIELDS.split_whitespace().any(|field| field == key.as_str()));
        let known: Document = known.map(|(key, value)| (key.clone(), value.clone())).collect();
        let mut fields: CommandFields = bsonx::from_document(&Context::root(), &known).map_err(|e| e.to_string())?;
        let (index, path, namespace) = (fields.index.0.clone(), std::mem::take(&mut fields.path), fields.index_namespace.take());
        let (criteria, filters) = fields.check(path)?;
        let clause = |(name, Raw(filter)): (&str, Raw)| Clause::parse(&Context::root().child(name), &filter).map_err(|e| e.to_string());
        let filters = filters.into_iter().map(clause).collect::<Result<_, _>>()?;
        let filter = namespace.as_ref().map(|Raw(filter)| filter.as_document().filter(|filter| filter.len() == 1));
        let predicate = filter.map(|filter| filter.and_then(|filter| filter.values().next()?.as_document()));
        if predicate.is_some_and(|predicate| predicate.is_none_or(|predicate| predicate.len() != 1 || !predicate.contains_key("$eq"))) {
            return Err("\"indexNamespace\" indexNamespace must be a document of the form { <path>: { $eq: <value> } }".to_owned());
        }
        Ok(Self { index, criteria, filters, has_index_namespace: namespace.is_some() })
    }

    /// The paths the filters compare.
    pub fn filter_paths(&self) -> Vec<&str> {
        self.filters.iter().flat_map(Clause::paths).collect()
    }

    pub fn has_filter(&self) -> bool {
        !self.filters.is_empty()
    }

    /// Checks the query against the index and resolves what the index decides.
    pub fn target(&self, index: &Engine, nested_enabled: bool, explains: bool) -> Result<Target, String> {
        let Criteria { path, average, trace, .. } = &self.criteria;
        let nested = index.vectors.schema.is_nested(path);
        if nested && !nested_enabled {
            return Err("Nested vector search is not supported on this cluster".to_owned());
        }
        if !nested && average.is_some() {
            return Err(format!(
                "\"nestedOptions\" requires a vector path within the index's nested root, but '{path}' is outside it. Specify a path under the \
                 index's \"nestedRoot\" field, or remove \"nestedOptions\" to query '{path}' as a standard vector field."
            ));
        }
        let filters = || self.filters.iter().map(|filter| filter.query(index)).collect();
        let target = self.criteria.target(index, format!("{path} is not indexed as vector"), filters)?;
        if target.candidates.is_some() && trace.is_some() && !explains {
            return Err("Query must be run in explain mode, because 'explainOptions' are present.".to_owned());
        }
        Ok(target)
    }
}

/// The `vectorSearch` operator: the documents whose vectors are nearest to a vector.
#[derive(Debug, Deserialize)]
#[serde(try_from = "OperatorFields")]
pub struct VectorSearch {
    pub criteria: Criteria,
    score: Option<Score>,
    filters: Box<[Nested]>,
}

impl TryFrom<OperatorFields> for VectorSearch {
    type Error = String;

    fn try_from(mut fields: OperatorFields) -> Result<Self, String> {
        let Ok([FieldPath(path)]) = <[FieldPath; 1]>::try_from(std::mem::take(&mut fields.path.0)) else {
            return Err("vectorSearch can have only one field path".to_owned());
        };
        let score = fields.score.take();
        let (criteria, filters) = fields.check(path)?;
        Ok(Self { criteria, score, filters: filters.into_iter().map(|(_, filter)| filter).collect() })
    }
}

impl Operator for VectorSearch {
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let filters = || self.filters.iter().map(|filter| filter.query(index)).collect();
        let target = self.criteria.target(index, format!("{} must be indexed as \"vector\".", self.criteria.path), filters)?;
        let limit = self.criteria.limit;
        if matches!(&self.score, None | Some(Score::Boost(_))) && self.score.as_ref().is_none_or(|score| score.paths().is_empty()) {
            // As in the reference, an exact search does not apply a boost (`ExactVectorSearchQuery`).
            let score = self.score.as_ref().filter(|_| target.candidates.is_some());
            return Score::apply(score, index, nearest(index, &target, limit, |_| true));
        }
        // A score that can change the order decides which of the candidates are the best.
        let candidates = target.candidates.unwrap_or(usize::MAX);
        let scored =
            |keep: &dyn Fn(engine::DocId) -> bool| Score::apply(self.score.as_ref(), index, nearest(index, &target, candidates, keep));
        let mut best = scored(&|_| true)?.run(index);
        best.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let best: HashSet<engine::DocId> = best.into_iter().take(limit).map(|(doc, _)| doc).collect();
        scored(&|doc| best.contains(&doc))
    }

    fn children(&self) -> Vec<&Nested> {
        self.filters.iter().collect()
    }
}

/// The `knnBeta` operator, the older form of `vectorSearch` (`KnnQueryFactory`).
#[derive(Debug, Deserialize)]
pub struct KnnBeta {
    score: Option<Score>,
    path: OneOrMore<FieldPath>,
    vector: NonEmptyList<Number>,
    filter: Option<Box<Nested>>,
    k: Bounded<1, { i32::MAX }>,
}

/// An element of a vector (`BsonNumberField`).
#[derive(Debug, Deserialize)]
#[serde(try_from = "Raw")]
struct Number(f64);

impl TryFrom<Raw> for Number {
    type Error = &'static str;

    fn try_from(Raw(value): Raw) -> Result<Self, Self::Error> {
        bson::deserialize_from_bson(value).map(Self).map_err(|_e| "must be a int32, int64, or double")
    }
}

impl Operator for KnnBeta {
    #[expect(clippy::cast_possible_truncation, clippy::as_conversions, reason = "the reference narrows the vector to floats")]
    fn query(&self, index: &Engine) -> Result<Query, String> {
        let vector = Vector::Float(self.vector.0.iter().map(|Number(value)| *value as f32).collect());
        let k = usize::try_from(self.k.0).unwrap_or_default();
        let mut targets = Vec::new();
        for FieldPath(path) in &self.path.0 {
            let mut fields = index.vectors.schema.fields.iter().enumerate();
            let (position, field) = fields.find(|(_, field)| field.path == *path).ok_or(format!("{path} is not indexed as knnVector"))?;
            let (indexed, queried) = (field.dimensions, vector.dimensions());
            if indexed != queried {
                return Err(format!("knnVector field is indexed with {indexed} dimensions but queried with {queried}"));
            }
            if field.similarity == VectorSimilarity::Cosine && vector.is_zero() {
                return Err("Cosine similarity cannot be calculated against a zero knnVector.".to_owned());
            }
            targets.push(Target { field: position, vector: vector.clone(), candidates: Some(k), filter: None });
        }
        let filter = self.filter.iter().map(|filter| filter.query(index)).collect::<Result<_, _>>()?;
        let filter = every(filter);
        let found = targets.into_iter().map(|target| nearest(index, &Target { filter: filter.clone(), ..target }, k, |_| true));
        // Explain shows what the search of this operator is rewritten to; Lucene rewrites a search
        // that found nothing to `MatchNoDocsQuery`.
        let found = found.map(|found| match found {
            Query::Labeled(Label::Leaf(leaf), hits) => {
                let class = if matches!(hits.as_ref(), Query::Nearest(found, ..) if found.is_empty()) {
                    "MatchNoDocsQuery"
                } else {
                    "DocAndScoreQuery"
                };
                hits.leaf(class, Some(Document::new()), leaf.text)
            }
            other => other,
        });
        Score::apply(self.score.as_ref(), index, Query::compose(found.collect(), super::Occur::Should))
    }

    fn paths(&self) -> Result<Paths, String> {
        Ok(field_paths(&self.path.0, self.score.as_ref()))
    }

    fn children(&self) -> Vec<&Nested> {
        self.filter.iter().map(Box::as_ref).collect()
    }
}

/// The `limit` documents nearest to the target, without those that `keep` refuses.
fn nearest(index: &Engine, target: &Target, limit: usize, keep: impl Fn(engine::DocId) -> bool) -> Query {
    let Target { field, vector, candidates, filter } = target;
    let search = Search { field: *field, vector, candidates: *candidates, limit, filter: filter.as_ref(), average: false };
    let found = index.nearest(&search).into_iter().take(target.candidates.unwrap_or(limit)).map(|(score, doc)| (doc, score));
    let mut found: Matches = found.collect();
    // An exact search looks at every document with a vector.
    let searched = if target.candidates.is_some() { found.len() } else { index.searched(&search) };
    let Some(field) = index.vectors.schema.fields.get(target.field) else {
        return Query::Nearest(Vec::new(), 0, Box::default());
    };
    let (text, args) = (target.text(index, field, &found), target.plan(field, None, Some(found.len())).remove("args"));
    let approximate = candidates.map(|candidates| Approximate { candidates, found: found.iter().map(|(doc, _)| *doc).collect() });
    let knn = Knn { path: field.path.clone(), filter: filter.clone().map(Box::new), approximate };
    found.truncate(limit);
    found.retain(|(doc, _)| keep(*doc));
    found.sort_unstable_by_key(|(doc, _)| *doc);
    Query::Nearest(found, searched, Box::new(knn)).leaf("WrappedKnnQuery", args.and_then(|args| args.as_document().cloned()), text)
}

/// The documents that match every query; `None` when there are no queries.
fn every(filters: Vec<Query>) -> Option<Query> {
    (!filters.is_empty()).then(|| Query::compose(filters, super::Occur::Filter))
}

#[cfg(test)]
mod tests {
    use bson::doc;
    use rstest::rstest;

    use super::*;
    use crate::definition::{IndexKind, parse_stored};
    use crate::engine::vector::Schema;

    fn index() -> Engine {
        let fields = bson::bson!([
            {"type": "vector", "path": "v", "numDimensions": 2, "similarity": "cosine"},
            {"type": "vector", "path": "docs.v", "numDimensions": 2, "similarity": "euclidean"},
            {"type": "vector", "path": "b", "numDimensions": 8, "similarity": "dotProduct", "quantization": "binary"},
            {"type": "filter", "path": "genre"},
        ]);
        let definition = doc! {"fields": fields, "nestedRoot": "docs"};
        let schema = Schema::from(&parse_stored(IndexKind::VectorSearch, &definition).unwrap());
        Engine::new("i", &definition).with_vectors(schema)
    }

    fn query(extra: Document) -> Result<VectorQuery, String> {
        let mut command = doc! {"vectorSearch": "c", "$db": "d", "index": "i", "path": "v", "queryVector": [3.0, 4.0], "limit": 2};
        command.extend(extra);
        VectorQuery::parse(&command)
    }

    #[rstest]
    #[case(doc! {"limit": 0}, "\"limit\" must be positive")]
    #[case(doc! {"index": ""}, "\"index\" cannot be empty")]
    #[case(doc! {"numCandidates": 10001}, "\"numCandidates\" must be within bounds [1..10000]")]
    #[case(doc! {"numCandidates": 1}, "limit should be less than or equal to numCandidates")]
    #[case(doc! {"limit": 10001}, "limit cannot exceed 10000")]
    #[case(doc! {"exact": true, "numCandidates": 5}, "\"numCandidates\" must be omitted when \"exact\" is set to true")]
    #[case(doc! {"query": "text"}, "Exactly one and only one of query and queryVector can be present")]
    #[case(doc! {"queryVector": "1,0"}, "\"queryVector\" Unexpected type found when parsing vector")]
    #[case(doc! {"queryVector": [1.0, "0"]}, "Unsupported BsonValue type: STRING")]
    #[case(doc! {"queryVector": [1.0, f64::NAN]}, "'queryVector' contains a non-finite value (Infinity or NaN) at position [1]. All values in \"queryVector\" must be finite.")]
    #[case(doc! {"queryVector": [1e300, 0.0]}, "'queryVector' contains a non-finite value (Infinity or NaN) at position [0]. All values in \"queryVector\" must be finite.")]
    #[case(doc! {"filter": 5}, "\"filter\" filter must be a document")]
    #[case(doc! {"filter": {"genre": {"$in": []}}}, "\"filter.genre.$in\" cannot be empty")]
    #[case(doc! {"filter": {"genre": {"$in": ["a", 1]}}}, "\"filter.genre.$in\" must have elements of the same type")]
    #[case(doc! {"filter": {"genre": {"$eq": ["a"]}}}, "\"filter.genre.$eq\" must be a boolean, objectId, number, string, date, uuid, or null")]
    #[case(doc! {"filter": {"genre": {"$exists": 1}}}, "\"filter.genre.$exists\" must be a boolean")]
    #[case(doc! {"filter": {"year": {"$gt": {"type": "Point", "coordinates": [0, 0]}}}}, "\"filter.year.$gt\" Type is not supported: GEO")]
    #[case(doc! {"filter": {"year": {"$lte": null}}}, "\"filter.year.$lte\" Type is not supported: NULL")]
    #[case(doc! {"filter": {"year": {"$lt": [1]}}}, "\"filter.year.$lt\" Type is not supported: ARRAY")]
    #[case(doc! {"filter": {"genre": {"$eq": "a", "$regex": "b"}}}, "\"filter.genre\" unrecognized field \"$regex\". Expected fields are: $eq, $exists, $gt, $gte, $in, $lt, $lte, $ne, $nin, $not")]
    #[case(doc! {"filter": {"genre": {"$regex": "b"}}}, "\"filter.genre\" at least one of [$gt, $gte, $lt, $lte, $eq, $ne, $in, $nin, $exists, $not] must be present")]
    #[case(doc! {"filter": {"$and": []}}, "\"filter\" cannot be empty")]
    #[case(doc! {"nestedOptions": {"scoreMode": "sum"}}, "scoreMode: \"sum\" is not supported. Accepted values are \"max\" or \"avg\"")]
    #[case(doc! {"nestedOptions": {"mode": "max"}}, "\"nestedOptions\" unrecognized field \"mode\". Expected fields are: scoreMode")]
    #[case(doc! {"explainOptions": {"traceDocumentIds": []}}, "\"explainOptions.traceDocumentIds\" cannot be empty")]
    #[case(doc! {"indexNamespace": {"tenant": "a"}}, "\"indexNamespace\" indexNamespace must be a document of the form { <path>: { $eq: <value> } }")]
    fn an_invalid_query_is_rejected_with_the_reference_text(#[case] extra: Document, #[case] error: &str) {
        assert_eq!(query(extra).map(|_| ()), Err(error.to_owned()));
    }

    #[rstest]
    #[case(doc! {"path": "genre"}, "genre is not indexed as vector")]
    #[case(doc! {"queryVector": [1.0]}, "vector field is indexed with 2 dimensions but queried with 1")]
    #[case(doc! {"queryVector": [0.0, 0.0]}, "Cosine similarity cannot be calculated against a zero vector.")]
    #[case(doc! {"filter": {"title": "x"}}, "Path 'title' needs to be indexed as filter")]
    #[case(doc! {"filter": {"title": {"$exists": true}}}, "Path 'title' needs to be indexed as filter")]
    #[case(doc! {"nestedOptions": {}}, "\"nestedOptions\" requires a vector path within the index's nested root, but 'v' is outside it. Specify a path under the index's \"nestedRoot\" field, or remove \"nestedOptions\" to query 'v' as a standard vector field.")]
    #[case(doc! {"explainOptions": {"traceDocumentIds": [1]}}, "Query must be run in explain mode, because 'explainOptions' are present.")]
    #[case(doc! {"path": "b", "queryVector": bson::Binary { subtype: bson::spec::BinarySubtype::Vector, bytes: vec![0x10, 0, 0x80] }}, "Binary vectors can only be used with fields indexed with Euclidean similarity but indexed similarity is DOT_PRODUCT")]
    fn a_query_the_index_cannot_answer_is_rejected_with_the_reference_text(#[case] extra: Document, #[case] error: &str) {
        let target = query(extra).unwrap().target(&index(), true, false);
        assert_eq!(target.map(|_| ()), Err(error.to_owned()));
    }

    #[test]
    fn the_index_decides_the_vector_and_the_candidates() {
        let target = query(doc! {}).unwrap().target(&index(), true, false).unwrap();
        assert_eq!((target.field, target.vector, target.candidates), (0, Vector::Float(vec![3.0, 4.0]), Some(100)));
        let binary = query(doc! {"path": "b", "queryVector": vec![1.0; 8], "limit": 20}).unwrap().target(&index(), true, false).unwrap();
        assert_eq!(binary.candidates, Some(320));
        assert_eq!(query(doc! {"exact": true}).unwrap().target(&index(), true, false).unwrap().candidates, None);
    }

    #[test]
    fn a_nested_path_needs_the_feature() {
        let target = query(doc! {"path": "docs.v"}).unwrap().target(&index(), false, false);
        assert_eq!(target.map(|_| ()), Err("Nested vector search is not supported on this cluster".to_owned()));
    }

    /// A search index with two vector fields and a token to filter on.
    fn operate(query: Document) -> Result<Vec<(i32, f32)>, String> {
        let vector = |similarity: &str| doc! {"type": "vector", "numDimensions": 2, "similarity": similarity};
        let fields = doc! {"v": vector("euclidean"), "c": vector("cosine"), "tag": {"type": "token"}, "n": {"type": "number"}};
        let definition = doc! {"mappings": {"fields": fields}};
        let schema = Schema::from(&parse_stored(IndexKind::Search, &definition).unwrap());
        let mut engine = Engine::new("i", &definition).with_vectors(schema);
        engine.upsert(&doc! {"_id": 1, "v": [1.0, 0.0], "tag": "a"});
        engine.upsert(&doc! {"_id": 2, "v": [0.0, 1.0], "tag": "b"});
        engine.upsert(&doc! {"_id": 3, "v": [-1.0, 0.0], "tag": "b", "n": 10});
        let operator = crate::query::parse_operator(&Context::root(), &query).map_err(|e| e.to_string())?;
        let hits = operator.query(&engine)?.run(&engine);
        Ok(hits.iter().map(|(doc, score)| (engine.id_of(*doc).unwrap().as_i32().unwrap(), *score)).collect())
    }

    #[rstest]
    #[case(doc! {"vectorSearch": {"path": "v", "queryVector": [1, 0], "limit": 2}}, &[(1, 1.0), (2, 1.0 / 3.0)])]
    #[case(doc! {"vectorSearch": {"path": "v", "queryVector": [1, 0], "limit": 1, "exact": true, "filter": {"equals": {"path": "tag", "value": "b"}}, "score": {"boost": {"value": 3}}}}, &[(2, 1.0 / 3.0)])]
    #[case::a_score_decides_which_are_the_best(doc! {"vectorSearch": {"path": "v", "queryVector": [1, 0], "limit": 1, "numCandidates": 3, "score": {"boost": {"path": "n", "undefined": 1}}}}, &[(3, 2.0)])]
    #[case(doc! {"knnBeta": {"path": "v", "vector": [1, 0], "k": 5, "filter": {"equals": {"path": "tag", "value": "b"}}}}, &[(2, 1.0 / 3.0), (3, 0.2)])]
    fn the_operators_of_search_find_the_nearest_documents(#[case] query: Document, #[case] expected: &[(i32, f32)]) {
        assert_eq!(operate(query).unwrap(), expected);
    }

    #[rstest]
    #[case(doc! {"vectorSearch": {"path": ["v", "c"], "queryVector": [1, 0], "limit": 1}}, "\"vectorSearch\" vectorSearch can have only one field path")]
    #[case(doc! {"vectorSearch": {"path": "v", "queryVector": "abc", "limit": 1}}, "\"vectorSearch.queryVector\" Unexpected type found when parsing vector")]
    #[case(doc! {"vectorSearch": {"path": "tag", "queryVector": [1, 0], "limit": 1}}, "tag must be indexed as \"vector\".")]
    #[case(doc! {"compound": {"must": [{"vectorSearch": {"path": "v", "queryVector": [1, 0], "limit": 1}}]}}, "\"compound.must[0].vectorSearch\" vectorSearch is not allowed to be nested")]
    #[case(doc! {"knnBeta": {"path": "v", "vector": [1, 0], "k": 1, "filter": {"knnBeta": {"path": "v", "vector": [1, 0], "k": 1}}}}, "\"knnBeta.filter.knnBeta\" knnBeta is not allowed to be nested")]
    #[case(doc! {"knnBeta": {"path": "v", "vector": [1, "0"], "k": 0}}, "\"knnBeta.vector[1]\" must be a int32, int64, or double")]
    #[case(doc! {"knnBeta": {"path": "c", "vector": [0, 0], "k": 1}}, "Cosine similarity cannot be calculated against a zero knnVector.")]
    fn an_invalid_operator_is_rejected_with_the_reference_text(#[case] query: Document, #[case] error: &str) {
        assert_eq!(operate(query), Err(error.to_owned()));
    }
}
