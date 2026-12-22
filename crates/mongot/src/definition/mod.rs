//! The definition of an index: what the user sends to create or update it, checked as the
//! reference checks it, and written back in the catalog form and the user form.

mod analyzers;
mod embedding;
mod fields;
mod pattern;
mod rules;
mod sort;
mod validate;
mod vector;

use bson::{Bson, Document, doc};

pub use analyzers::*;
pub use embedding::*;
pub use fields::*;
pub use rules::*;
pub use sort::*;
pub use validate::{DEFAULT_MAX_EMBEDDED_LAYERS, Stage};
pub use vector::*;

use crate::bsonx::{self, Context, Parsed};
use embedding::auto_embed_conflict;
pub(crate) use rules::rule;
use rules::{model, one, repeats, unless};

/// Search or vector search, named as in commands and stored definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IndexKind {
    #[default]
    Search,
    VectorSearch,
}

/// The top-level fields a definition of `kind` is read from.
pub fn field_names(kind: IndexKind) -> impl Iterator<Item = &'static str> {
    match kind {
        IndexKind::Search => SEARCH_FIELDS,
        IndexKind::VectorSearch => VECTOR_FIELDS,
    }
    .split_whitespace()
}

/// A parsed index definition.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(untagged)]
pub enum IndexDefinition {
    Search(SearchDefinition),
    Vector(VectorDefinition),
}

rule!(
    Analyzers(Vec<CustomAnalyzer> = "Vec<CustomAnalyzer>"),
    analyzers => unless(
        !repeats(analyzers.iter().map(|analyzer| &analyzer.name.0)),
        "cannot contain elements with the same name"
    )
);
rule!(
    TypeSets(Vec<TypeSet> = "Vec<TypeSet>"),
    sets => if repeats(sets.iter().map(|set| &set.name.0)) {
        Some("cannot contain elements with the same name")
    } else {
        unless(!sets.is_empty(), "cannot be empty")
    }
);
rule!(
    VectorFields(Vec<Typed<VectorField>> = "Vec<Typed<VectorField>>"),
    fields => unless(
        !repeats(fields.iter().map(Typed::path)),
        "Vector and filter fields should have distinct paths"
    )
);

model! {
    /// The definition of a `search` index.
    pub struct SearchDefinition {
        pub analyzer: Option<String>,
        pub search_analyzer: Option<String>,
        pub mappings: DocumentField,
        pub analyzers: Option<Analyzers>,
        pub stored_source: Option<StoredSource>,
        pub type_sets: Option<TypeSets>,
        pub sort: Option<Sort>,
        pub synonyms: Option<Vec<Synonym>>,
        #[serde(default = "one")]
        pub num_partitions: Partitions,
    }

    /// The definition of a `vectorSearch` index.
    pub struct VectorDefinition {
        pub fields: VectorFields,
        pub index_namespace: Option<IndexNamespace>,
        #[serde(default = "one")]
        pub num_partitions: Partitions,
        pub stored_source: Option<StoredSource>,
        pub nested_root: Option<String>,
    }

    pub struct IndexNamespace { pub path: String }

    /// One entry of `synonyms`: a collection of synonym documents and how to analyze them.
    pub struct Synonym {
        pub name: NonEmpty,
        pub source: SynonymSource,
        pub analyzer: NonEmpty,
    }

    pub struct SynonymSource { pub collection: NonEmpty }
}

/// The fields of the two kinds of definition. `nestedRoot` is read for both: on a search index
/// it is an error.
const SEARCH_FIELDS: &str = "analyzer searchAnalyzer mappings analyzers storedSource typeSets sort \
    synonyms numPartitions nestedRoot";
const VECTOR_FIELDS: &str = "fields indexNamespace numPartitions storedSource nestedRoot";

/// Parses a definition as `createSearchIndexes` does. Errors name fields below `context`.
/// Top-level fields that no definition has are ignored, as the reference ignores them here.
pub fn parse(kind: IndexKind, definition: &Document, context: &Context) -> Parsed<IndexDefinition> {
    let defined = |(key, _): &(&String, &Bson)| field_names(kind).any(|field| field == *key);
    let defined = definition.iter().filter(defined);
    let definition = defined.map(|(key, value)| (key.clone(), value.clone())).collect();
    parse_closed(kind, &definition, context)
}

/// Parses a definition as `updateSearchIndex` does: like [`parse`], but an unknown top-level
/// field is an error.
pub fn parse_closed(kind: IndexKind, definition: &Document, context: &Context) -> Parsed<IndexDefinition> {
    let misplaced = !matches!(definition.get("nestedRoot"), None | Some(Bson::Null));
    match kind {
        IndexKind::Search if misplaced => Err(context.error(
            "`nestedRoot` is not supported in search index definitions. Remove `nestedRoot` from \
             the definition, or set the index `type` to `\"vectorSearch\"` if you intended to \
             create a vector search index.",
        )),
        IndexKind::Search => bsonx::from_document(context, definition).map(IndexDefinition::Search),
        IndexKind::VectorSearch => {
            let mut vector: VectorDefinition = bsonx::from_document(context, definition)?;
            if let Some(problem) = vector::engine_problem(&vector) {
                return Err(context.error(problem));
            }
            vector.resolve()?;
            Ok(IndexDefinition::Vector(vector))
        }
    }
}

/// Parses the definition of a catalog entry. It may not repeat a synonym mapping name, which
/// the commands allow. An error makes the index fail with `Invalid definition: <error>`.
pub fn parse_stored(kind: IndexKind, definition: &Document) -> Parsed<IndexDefinition> {
    let parsed = parse(kind, definition, &Context::root())?;
    if matches!(&parsed, IndexDefinition::Vector(vector) if vector.fields.0.is_empty()) {
        return Err(bsonx::ParseError::plain("\"fields\" cannot be empty"));
    }
    if let IndexDefinition::Vector(vector) = &parsed
        && let Some(problem) = vector::unsupported_engine(vector)
    {
        return Err(bsonx::ParseError::plain(problem));
    }
    if let IndexDefinition::Search(search) = &parsed {
        let synonyms = search.synonyms.iter().flatten();
        if repeats(synonyms.map(|synonym| &synonym.name.0)) {
            let problem = "\"synonyms\" cannot contain elements with the same name";
            return Err(bsonx::ParseError::plain(problem));
        }
        let is_defined = |name: &str| search.type_sets.iter().flat_map(|sets| &sets.0).any(|set| set.name.0 == name);
        let undefined: Vec<&str> = used_type_sets(&search.mappings).into_iter().filter(|name| !is_defined(name)).collect();
        if !undefined.is_empty() {
            let problem = format!("Invalid typeSets defined in index definition: [{}]", undefined.join(", "));
            return Err(bsonx::ParseError::plain(problem));
        }
        if let Some(problem) = auto_embed_conflict(search) {
            return Err(bsonx::ParseError::plain(problem));
        }
    }
    Ok(parsed)
}

impl IndexDefinition {
    pub fn kind(&self) -> IndexKind {
        match self {
            Self::Search(_) => IndexKind::Search,
            Self::Vector(_) => IndexKind::VectorSearch,
        }
    }

    /// Whether creating `other` over this index changes nothing (`IndexMapper.areEquivalent`,
    /// IndexMapper.java:184): the sort of a search index and the stored source and nested root
    /// of a vector index are not compared.
    pub fn is_equivalent(&self, other: &Self) -> bool {
        let compared = |definition: &Self| {
            let ignored: &[&str] = match definition {
                Self::Search(_) => &["sort"],
                Self::Vector(_) => &["storedSource", "nestedRoot"],
            };
            let fields = definition.to_internal().into_iter();
            fields.filter(|(key, _)| !ignored.contains(&key.as_str())).collect::<Document>()
        };
        compared(self) == compared(other)
    }

    /// The definition fields of the catalog entry, defaults included. The identity and version
    /// fields around them belong to the catalog.
    pub fn to_internal(&self) -> Document {
        // The model holds strings, numbers, booleans and documents only, which always serialize.
        bson::serialize_to_document(self).unwrap_or_default()
    }

    /// The definition as `$listSearchIndexes` shows it: values that say what the index does
    /// anyway (no custom analyzers, nothing stored, one partition) are left out.
    pub fn to_external(&self) -> Document {
        let implied = doc! {"analyzers": [], "storedSource": false, "numPartitions": 1};
        let stated = |(key, value): &(String, Bson)| implied.get(key) != Some(value);
        self.to_internal().into_iter().filter(stated).collect()
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// What `createSearchIndexes` answers for one index: the error text, or nothing.
    fn create(kind: IndexKind, definition: &Document) -> Option<String> {
        let context = Context::root().child("userCommand").child("indexes").element(0);
        match parse(kind, definition, &context) {
            Err(error) => Some(error.to_string()),
            Ok(parsed) => parsed.validate("default", 1).err().map(|(_, message)| message),
        }
    }

    /// Every create in the conformance scenarios of this area that names its reply.
    #[rstest]
    #[case("08e-analyzers-validation.yaml")]
    #[case("03-index-management.yaml")]
    #[case("09-vector.yaml")]
    #[case("07c-query-features.yaml")]
    #[case("07d-query-features.yaml")]
    #[case("07e-query-coverage.yaml")]
    #[case("07f-sort-and-scoring-coverage.yaml")]
    #[case("08c-analyzers-fields.yaml")]
    fn creates_answer_as_the_scenarios_say(#[case] file: &str) {
        let path = format!("{}/../../conformance/scenarios/{file}", env!("CARGO_MANIFEST_DIR"));
        let scenarios: serde_json::Value = serde_norway::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut failures = Vec::new();
        let mut checked = 0;
        for scenario in scenarios["scenarios"].as_array().unwrap() {
            for step in scenario["steps"].as_array().unwrap() {
                let indexes = &step["client"]["send"]["userCommand"]["indexes"];
                let reply = &step["expect"]["reply"];
                let expected = match (&reply["errmsg"], &reply["ok"]) {
                    (serde_json::Value::String(message), _) => Some(message.clone()),
                    (serde_json::Value::Null, ok) if ok == 1 => None,
                    _ => continue,
                };
                let [index] = indexes.as_array().map(Vec::as_slice).unwrap_or_default() else {
                    continue;
                };
                let Some(definition) = index["definition"].as_object() else {
                    continue;
                };
                let definition = Document::try_from(definition.clone()).unwrap();
                let kind = if index["type"] == "vectorSearch" { IndexKind::VectorSearch } else { IndexKind::Search };
                let known_request_error = expected.as_deref().is_some_and(|m| {
                    m.contains("indexes[0].type\"")
                        || m.contains("already exists")
                        || m.contains("injected")
                        || m.contains("duplicate index names")
                        || m.contains("view pipeline")
                        || m.contains("topology")
                        || m.contains("indexes[0]\" unrecognized field \"fields\"")
                        || m.contains("\"userCommand\" unrecognized")
                        || m.contains("View pipeline is required")
                        || m.contains("duplicate ids")
                });
                if known_request_error {
                    continue;
                }
                checked += 1;
                let actual = create(kind, &definition);
                if actual != expected {
                    failures.push(format!("{}\n  expected {expected:?}\n  actual   {actual:?}", scenario["id"]));
                }
            }
        }
        assert!(failures.is_empty(), "{} of {checked} differ:\n{}", failures.len(), failures.join("\n"));
    }

    #[test]
    fn a_definition_is_written_with_its_defaults_and_without_what_it_does_not_have() {
        let user = doc! {"mappings": {"fields": {"title": [{"type": "token"}, {"type": "string", "multi": {"en": {"type": "string", "analyzer": "lucene.english"}}}]}}, "analyzers": [], "storedSource": false, "comment": "kept by create only"};
        let parsed = parse(IndexKind::Search, &user, &Context::root()).unwrap();
        let string = doc! {"type": "string", "indexOptions": "offsets", "store": true, "norms": "include"};
        let mut with_multi = string.clone();
        with_multi.insert(
            "multi",
            doc! {"en": {"type": "string", "analyzer": "lucene.english", "indexOptions": "offsets", "store": true, "norms": "include"}},
        );
        let mappings = doc! {"dynamic": false, "fields": {"title": [with_multi, {"type": "token"}]}};
        assert_eq!(parsed.to_internal(), doc! {"numPartitions": 1, "mappings": mappings.clone(), "analyzers": [], "storedSource": false});
        assert_eq!(parsed.to_external(), doc! {"mappings": mappings});
    }

    #[test]
    fn a_vector_definition_is_written_in_the_catalog_order() {
        let user = doc! {"fields": [{"type": "vector", "path": "v", "numDimensions": 3, "similarity": "cosine", "hnswOptions": {"maxEdges": 32}}, {"type": "filter", "path": "f"}], "nestedRoot": "v", "numPartitions": 2};
        let parsed = parse(IndexKind::VectorSearch, &user, &Context::root()).unwrap();
        assert_eq!(parsed.validate("default", DEFAULT_MAX_EMBEDDED_LAYERS), Ok(()));
        let fields = bson::bson!([{"type": "vector", "path": "v", "numDimensions": 3, "hnswOptions": {"maxEdges": 32}, "similarity": "cosine"}, {"type": "filter", "path": "f"}]);
        assert_eq!(parsed.to_internal(), doc! {"numPartitions": 2, "nestedRoot": "v", "fields": fields});
    }

    #[rstest]
    #[case(doc! {"mappings": {"dynamic": true}, "extra": 1}, "unrecognized field \"extra\". Expected fields are: analyzer, analyzers, mappings, numPartitions, searchAnalyzer, sort, storedSource, synonyms, typeSets")]
    #[case(doc! {"analyzer": "lucene.standard"}, "\"mappings\" is required")]
    fn an_update_rejects_what_a_create_ignores(#[case] definition: Document, #[case] message: &str) {
        let error = parse_closed(IndexKind::Search, &definition, &Context::root()).unwrap_err();
        assert_eq!(error.to_string(), message);
    }

    /// As `TypeSetDefinition.Fields.TYPES` and `SearchIndexDefinition.Fields.TYPE_SETS` check them.
    #[rstest]
    #[case::same_type(vec![doc! {"name": "t", "types": [{"type": "number"}, {"type": "number", "representation": "int64"}]}], "\"typeSets[0].types\" cannot contain elements with the same type")]
    #[case::document(vec![doc! {"name": "t", "types": [{"type": "string"}, {"type": "document"}, {"type": "embeddedDocuments"}]}], "\"typeSets[0].types\" The following field type definitions are disallowed in a typeSet definition: [DOCUMENT, EMBEDDED_DOCUMENTS]")]
    #[case::same_name(vec![doc! {"name": "t", "types": [{"type": "token"}]}, doc! {"name": "t", "types": [{"type": "date"}]}], "\"typeSets\" cannot contain elements with the same name")]
    #[case::no_types(vec![doc! {"name": "t", "types": []}], "\"typeSets[0].types\" cannot be empty")]
    fn a_type_set_is_checked_as_in_java(#[case] sets: Vec<Document>, #[case] message: &str) {
        let definition = doc! {"mappings": {"dynamic": {"typeSet": "t"}}, "typeSets": sets};
        let error = parse(IndexKind::Search, &definition, &Context::root()).unwrap_err();
        assert_eq!(error.to_string(), message);
    }

    /// Takes minutes when a level is read more than once.
    #[test]
    fn a_deeply_nested_definition_is_read_level_by_level() {
        let nested =
            (0..1000).fold(doc! {"type": "string"}, |inner, _| doc! {"type": "document", "fields": {"a": [inner, {"type": "token"}]}});
        let definition = doc! {"mappings": {"fields": {"a": nested}}};
        let parsed = crate::on_command_stack(move || parse(IndexKind::Search, &definition, &Context::root()).map(drop));
        assert_eq!(parsed.map_err(|e| e.to_string()), Ok(()));
    }

    #[test]
    fn a_stored_definition_may_not_repeat_a_synonym_name() {
        let synonym = doc! {"name": "m", "analyzer": "lucene.standard", "source": {"collection": "s"}};
        let stored = doc! {"indexID": 1, "mappings": {"dynamic": true}, "synonyms": [synonym.clone(), synonym]};
        let error = parse_stored(IndexKind::Search, &stored).unwrap_err();
        assert_eq!(error.to_string(), "\"synonyms\" cannot contain elements with the same name");
    }

    /// `createSearchIndexes` accepts it as the reference does. Served, it would show the documents of
    /// every namespace, so the stored definition fails.
    #[rstest]
    #[case::a_namespace(doc! {"indexNamespace": {"path": "tenant"}}, doc! {})]
    #[case::a_custom_engine(doc! {}, doc! {"engine": "custom"})]
    fn an_index_of_another_engine_is_created_and_fails_when_stored(#[case] options: Document, #[case] field: Document) {
        const UNSUPPORTED: &str = "Custom vector engine indexes are not supported in the community build";
        let mut vector = doc! {"type": "vector", "path": "v", "numDimensions": 2, "similarity": "euclidean"};
        vector.extend(field);
        let mut definition = doc! {"fields": [vector]};
        definition.extend(options);
        assert_eq!(create(IndexKind::VectorSearch, &definition), None);
        assert_eq!(parse_stored(IndexKind::VectorSearch, &definition).unwrap_err().to_string(), UNSUPPORTED);
    }

    #[rstest]
    #[case::no_vector(doc! {"type": "text", "path": "a", "model": "voyage-4"}, "indexNamespace is only supported with vector fields of type \"vector\"")]
    #[case::two_vectors(doc! {"type": "vector", "path": "w", "numDimensions": 2, "similarity": "euclidean"}, "a vectorlite index supports exactly one vector field")]
    fn a_namespace_needs_one_vector_field(#[case] other: Document, #[case] problem: &str) {
        let vector = doc! {"type": "vector", "path": "v", "numDimensions": 2, "similarity": "euclidean"};
        let definition = doc! {"fields": [vector, other], "indexNamespace": {"path": "tenant"}};
        let error = parse(IndexKind::VectorSearch, &definition, &Context::root()).unwrap_err();
        assert!(error.to_string().ends_with(problem), "{error}");
    }

    #[test]
    fn a_stored_definition_names_only_type_sets_it_has() {
        let nested = doc! {"type": "embeddedDocuments", "dynamic": {"typeSet": "numbers"}};
        let mut stored = doc! {"mappings": {"dynamic": {"typeSet": "nope"}, "fields": {"a": nested}}};
        stored.insert("typeSets", vec![doc! {"name": "numbers", "types": [{"type": "number"}]}]);
        let error = parse_stored(IndexKind::Search, &stored).unwrap_err();
        assert_eq!(error.to_string(), "Invalid typeSets defined in index definition: [nope]");
        stored.insert("mappings", doc! {"dynamic": {"typeSet": "numbers"}});
        assert!(parse_stored(IndexKind::Search, &stored).is_ok());
    }

    #[test]
    fn a_stored_definition_may_not_embed_a_geo_field_and_sort_is_not_compared() {
        let embed = doc! {"type": "autoEmbed", "model": "voyage-4", "modality": "text", "numDimensions": 8, "similarity": "cosine", "quantization": "float"};
        let stored = doc! {"mappings": {"fields": {"loc": [{"type": "geo"}, embed]}}};
        let error = parse_stored(IndexKind::Search, &stored).unwrap_err();
        assert!(error.to_string().starts_with("autoEmbed path(s) [loc] conflict with"), "{error}");

        let mappings = doc! {"dynamic": false, "fields": {"year": {"type": "number"}}};
        let parse = |definition| parse_stored(IndexKind::Search, &definition).unwrap();
        let sorted = parse(doc! {"mappings": mappings.clone(), "sort": {"year": 1}});
        assert!(sorted.is_equivalent(&parse(doc! {"mappings": mappings})));
        assert!(!sorted.is_equivalent(&parse(doc! {"mappings": {"dynamic": true}})));
    }
}
