//! The field model of a search index: which paths are indexed, and how. This is the one place
//! that reads the index definition document for the engine.

use std::collections::HashMap;
use std::sync::LazyLock;

use bson::{Bson, Document};
use serde::Deserialize;
use serde_with::{OneOrMany, serde_as};

use super::order::Order;
use super::typed::{GeoMapping, NumberMapping, TokenMapping};
use crate::analysis::{Analyzer, Autocomplete};
use crate::bsonx::{self, Context};
use crate::definition::{CustomAnalyzer, Norms, Sort};

pub use crate::definition::IndexOptions;

/// How matches in a string field are scored (`SimilarityDefinition`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Similarity {
    #[default]
    Bm25,
    /// Every match scores its boost (Lucene's `BooleanSimilarity`).
    Boolean,
    /// By the length of the terms ([`super::stable_tfl`]).
    StableTfl,
}

/// One indexed string field: a path, or one of its `multi` variants.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StringMapping {
    /// Names; [`Definition::named`] has the analyzers.
    analyzer: Option<String>,
    search_analyzer: Option<String>,
    pub index_options: IndexOptions,
    pub norms: Norms,
    pub similarity: Option<Similarity>,
    /// Whether the text is kept for highlighting; by default it is.
    pub store: Option<bool>,
    pub multi: HashMap<String, StringMapping>,
}

/// A path indexed for autocompletion.
#[derive(Debug, Deserialize)]
pub struct AutocompleteMapping {
    #[serde(flatten)]
    grams: Autocomplete,
    pub similarity: Option<Similarity>,
}

/// One of the types a path is indexed as.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum FieldType {
    String(StringMapping),
    Autocomplete(AutocompleteMapping),
    Number(NumberMapping),
    Token(TokenMapping),
    Geo(GeoMapping),
    Date,
    Boolean,
    ObjectId,
    Uuid,
    StringFacet,
    NumberFacet(NumberMapping),
    DateFacet,
    SortableStringBetaV1,
    SortableNumberBetaV1,
    SortableDateBetaV1,
    Document(Mappings),
    /// Each element of the array at the path is indexed as a document of its own.
    EmbeddedDocuments(Mappings),
    /// A `filter` field of a vector index: values of every type, each as it is.
    #[serde(skip)]
    Filter,
    #[serde(other)]
    Other,
}

impl FieldType {
    /// Gives `resolve` every name of an analyzer below this type.
    fn resolve(&mut self, resolve: &mut dyn FnMut(&str) -> Analyzer) {
        match self {
            Self::String(string) => {
                let names = |string: &StringMapping| [string.analyzer.clone(), string.search_analyzer.clone()];
                let names = names(string).into_iter().chain(string.multi.values().flat_map(names));
                names.flatten().for_each(|name| drop(resolve(&name)));
            }
            Self::Autocomplete(AutocompleteMapping { grams, .. }) => {
                if let Some(name) = &grams.analyzer_name {
                    grams.analyzer = resolve(name);
                }
            }
            Self::Document(below) | Self::EmbeddedDocuments(below) => {
                below.fields.values_mut().flatten().for_each(|kind| kind.resolve(resolve));
            }
            _ => {}
        }
    }
}

/// What the fields that a mapping does not name are indexed as: nothing, the default types, or
/// the types of one of the `typeSets`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Dynamic {
    Enabled(bool),
    #[serde(rename_all = "camelCase")]
    TypeSet {
        type_set: String,
    },
}

impl Default for Dynamic {
    fn default() -> Self {
        Self::Enabled(false)
    }
}

#[derive(Debug, Deserialize)]
struct TypeSet {
    name: String,
    types: Vec<FieldType>,
}

#[serde_as]
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Mappings {
    dynamic: Dynamic,
    #[serde_as(as = "HashMap<_, OneOrMany<_>>")]
    fields: HashMap<String, Vec<FieldType>>,
}

impl Mappings {
    /// Whether `wanted` holds for a type of any field, at any depth.
    fn any(&self, wanted: &dyn Fn(&FieldType) -> bool) -> bool {
        self.fields.values().flatten().any(|kind| {
            let below = match kind {
                FieldType::Document(below) | FieldType::EmbeddedDocuments(below) => below.any(wanted),
                _ => false,
            };
            wanted(kind) || below
        })
    }
}

/// A synonym mapping of the definition: its name, its analyzer and its source collection.
#[derive(Debug, Deserialize)]
pub struct SynonymSource {
    pub name: String,
    #[serde(rename = "analyzer")]
    analyzer_name: String,
    #[serde(skip)]
    pub analyzer: Analyzer,
    /// `collection`: the name of the collection in the database of the index.
    pub source: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum VectorIndexField {
    Filter {
        path: String,
    },
    #[serde(other)]
    Other,
}

/// The parts of an index definition that say what is indexed.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Definition {
    analyzer: Option<String>,
    search_analyzer: Option<String>,
    mappings: Mappings,
    /// The analyzers by every name in the definition that has one.
    #[serde(skip)]
    named: HashMap<String, Analyzer>,
    /// The fields of a vector index.
    fields: Vec<VectorIndexField>,
    type_sets: Vec<TypeSet>,
    pub synonyms: Vec<SynonymSource>,
    /// The definition as it was given.
    #[serde(skip)]
    pub document: Document,
    /// The order in which segments keep their documents, if the definition has one.
    #[serde(skip)]
    pub order: Option<Order>,
}

/// What a path outside `fields` is indexed as when its mappings are dynamic.
static DYNAMIC: LazyLock<[FieldType; 6]> = LazyLock::new(|| {
    let (string, number) = (FieldType::String(StringMapping::default()), FieldType::Number(NumberMapping::default()));
    [string, number, FieldType::Date, FieldType::Boolean, FieldType::ObjectId, FieldType::Uuid]
});

impl Definition {
    /// The field model of a user definition, or why the index cannot be built: a definition that
    /// does not parse, or an analyzer that does not exist.
    pub fn new(definition: &Document) -> Result<Self, String> {
        let mut model: Self = bson::deserialize_from_document(definition.clone()).map_err(|e| e.to_string())?;
        let custom = |analyzer: &Bson| bsonx::with_value::<CustomAnalyzer>(&Context::root(), analyzer).map_err(|e| e.to_string());
        let custom = definition.get_array("analyzers").into_iter().flatten().map(custom).collect::<Result<Vec<_>, _>>()?;
        let mut missing = None;
        let mut named = HashMap::new();
        let mut resolve = |name: &str| {
            let custom = || custom.iter().find(|custom| custom.name.0 == name).map(Analyzer::custom);
            let known = named.get(name).cloned().or_else(custom).or_else(|| Analyzer::stock(name));
            match &known {
                Some(analyzer) => drop(named.insert(name.to_owned(), analyzer.clone())),
                None => drop(missing.get_or_insert(format!("analyzer {name} does not exist"))),
            }
            known.unwrap_or_default()
        };
        [&model.analyzer, &model.search_analyzer].into_iter().flatten().for_each(|name| drop(resolve(name)));
        let dynamic = model.type_sets.iter_mut().flat_map(|set| &mut set.types);
        dynamic.chain(model.mappings.fields.values_mut().flatten()).for_each(|kind| kind.resolve(&mut resolve));
        model.synonyms.iter_mut().for_each(|synonym| synonym.analyzer = resolve(&synonym.analyzer_name));
        model.named = named;
        model.document = definition.clone();
        let sort = definition.get("sort").filter(|sort| **sort != Bson::Null);
        let sort = sort.map(|sort| bsonx::with_value::<Sort>(&Context::root().child("sort"), sort)).transpose();
        model.order = sort.map_err(|e| e.to_string())?.as_ref().map(Order::from);
        missing.map_or(Ok(model), Err)
    }

    /// The analyzer that indexes a string field.
    pub fn analyzer(&self, field: &StringMapping) -> Analyzer {
        self.first([&field.analyzer, &self.analyzer])
    }

    /// The analyzer for queries on a string field, or on an unmapped path when `field` is `None`.
    pub fn search_analyzer(&self, field: Option<&StringMapping>) -> Analyzer {
        let own = field.map_or([&None, &None], |field| [&field.search_analyzer, &field.analyzer]);
        self.first(own.into_iter().chain([&self.search_analyzer, &self.analyzer]))
    }

    /// The analyzer with the first name that is given.
    fn first<'n>(&self, names: impl IntoIterator<Item = &'n Option<String>>) -> Analyzer {
        names.into_iter().flatten().next().and_then(|name| self.named.get(name)).cloned().unwrap_or_default()
    }

    /// The types a dotted path is indexed as; none if the index does not cover it.
    pub fn types(&self, path: &str) -> &[FieldType] {
        if self.fields.iter().any(|field| matches!(field, VectorIndexField::Filter { path: filter } if filter == path)) {
            return &[FieldType::Filter];
        }
        let mut types: &[FieldType] = &[];
        // The fields that are named at this level, and what any other field below is.
        let mut level = Some((Some(&self.mappings.fields), &self.mappings.dynamic));
        for segment in path.split('.') {
            let Some((fields, dynamic)) = level else { return &[] };
            (types, level) = match fields.and_then(|fields| fields.get(segment)) {
                Some(field) => {
                    let types = field.as_slice();
                    let nested = types.iter().find_map(|kind| match kind {
                        FieldType::Document(children) | FieldType::EmbeddedDocuments(children) => Some(children),
                        _ => None,
                    });
                    (types, nested.map(|nested| (Some(&nested.fields), &nested.dynamic)))
                }
                None => (self.dynamic_types(dynamic), Some((None, dynamic))),
            };
        }
        types
    }

    /// The documents in the order that a segment keeps them in.
    pub fn ordered<'a>(&self, documents: impl IntoIterator<Item = &'a Document>) -> Vec<&'a Document> {
        let Some(order) = &self.order else {
            return documents.into_iter().collect();
        };
        let mut placed: Vec<_> = documents.into_iter().map(|document| (order.place(self, document), document)).collect();
        placed.sort_by(|(a, _), (b, _)| order.compare(a, b));
        placed.into_iter().map(|(_, document)| document).collect()
    }

    /// Whether this is a search index, and not a vector index.
    pub fn is_search(&self) -> bool {
        self.fields.is_empty()
    }

    /// Whether any path is indexed as embedded documents.
    pub fn has_embedded(&self) -> bool {
        self.mappings.any(&|kind| matches!(kind, FieldType::EmbeddedDocuments(_)))
    }

    /// Whether any field is a `stringFacet`, which Lucene keeps in the `$facets` field.
    pub fn has_string_facets(&self) -> bool {
        self.mappings.any(&|kind| matches!(kind, FieldType::StringFacet))
    }

    /// Whether any field names a similarity.
    pub fn has_similarity(&self) -> bool {
        let named = |string: &StringMapping| string.similarity.is_some();
        self.mappings.any(&|kind| match kind {
            FieldType::String(string) => named(string) || string.multi.values().any(named),
            FieldType::Autocomplete(mapping) => mapping.similarity.is_some(),
            _ => false,
        })
    }

    fn dynamic_types(&self, dynamic: &Dynamic) -> &[FieldType] {
        match dynamic {
            Dynamic::Enabled(enabled) => DYNAMIC.get(..).filter(|_| *enabled).unwrap_or_default(),
            Dynamic::TypeSet { type_set } => self.type_sets.iter().find(|set| set.name == *type_set).map_or(&[], |set| &set.types),
        }
    }

    /// The path of the embedded documents that `path` is a field of, if it is not a field of the
    /// root document.
    pub fn embedded_root<'a>(&self, path: &'a str) -> Option<&'a str> {
        let mut parents = std::iter::successors(path.rsplit_once('.'), |(parent, _)| parent.rsplit_once('.')).map(|(parent, _)| parent);
        parents.find(|parent| self.is_embedded(parent))
    }

    /// Whether the elements at `path` are indexed as documents of their own.
    pub fn is_embedded(&self, path: &str) -> bool {
        self.types(path).iter().any(|kind| matches!(kind, FieldType::EmbeddedDocuments(_)))
    }

    /// How `path` is indexed for autocompletion, if it is.
    pub fn autocomplete(&self, path: &str) -> Option<&Autocomplete> {
        self.types(path).iter().find_map(|kind| match kind {
            FieldType::Autocomplete(mapping) => Some(&mapping.grams),
            _ => None,
        })
    }

    /// How `path` is indexed as a string, if it is.
    pub fn string(&self, path: &str) -> Option<&StringMapping> {
        self.types(path).iter().find_map(|kind| match kind {
            FieldType::String(mapping) => Some(mapping),
            _ => None,
        })
    }
}

/// The values of `document` that are not documents or arrays, each with its dotted path.
/// Arrays do not add to the path.
pub fn leaves(document: &Document) -> Vec<(String, &Bson)> {
    fn collect<'a>(value: &'a Bson, path: String, out: &mut Vec<(String, &'a Bson)>) {
        match value {
            Bson::Document(inner) => inner.iter().for_each(|(key, value)| collect(value, format!("{path}.{key}"), out)),
            Bson::Array(items) => items.iter().for_each(|item| collect(item, path.clone(), out)),
            leaf => out.push((path, leaf)),
        }
    }
    let mut out = Vec::new();
    for (key, value) in document {
        collect(value, key.clone(), &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    fn definition(definition: Document) -> Definition {
        Definition::new(&definition).unwrap()
    }

    #[test]
    fn a_path_is_indexed_as_the_types_its_mapping_names() {
        let definition = definition(doc! {"mappings": {"fields": {
            "title": {"type": "string", "indexOptions": "docs"},
            "year": [{"type": "number", "representation": "int64"}, {"type": "token"}],
        }}});
        let options = definition.string("title").map(|title| title.index_options);
        assert_eq!(options, Some(IndexOptions::Docs));
        assert!(matches!(definition.types("year"), [FieldType::Number(_), FieldType::Token(_)]));
        assert!(definition.types("plot").is_empty());
    }

    #[test]
    fn dynamic_mappings_index_every_path_as_string_and_number() {
        let definition = definition(doc! {"mappings": {"dynamic": true}});
        assert!(matches!(definition.types("a.b"), [FieldType::String(_), FieldType::Number(_), ..]));
    }

    #[test]
    fn leaves_are_the_values_below_documents_and_arrays() {
        let document = doc! {"a": {"b": [{"c": "x"}, "y"]}, "n": 1.5};
        let paths: Vec<String> = leaves(&document).into_iter().map(|leaf| leaf.0).collect();
        assert_eq!(paths, ["a.b.c", "a.b", "n"]);
    }

    #[test]
    fn a_field_takes_its_search_analyzer_from_the_nearest_setting() {
        let definition = definition(doc! {"analyzer": "lucene.keyword", "mappings": {"fields": {
            "a": {"type": "string"},
            "b": {"type": "string", "analyzer": "lucene.english", "multi": {"m": {"type": "string", "searchAnalyzer": "lucene.standard"}}},
        }}});
        assert_eq!(definition.search_analyzer(definition.string("a")).name(), "lucene.keyword");
        assert_eq!(definition.search_analyzer(definition.string("b")).name(), "lucene.english");
        let multi = definition.string("b").and_then(|b| b.multi.get("m"));
        assert_eq!(definition.search_analyzer(multi).name(), "lucene.standard");
        assert_eq!(definition.search_analyzer(definition.string("c")).name(), "lucene.keyword");
    }
}

/// Checks the analyzers against the tokens that Lucene produced for the conformance scenarios:
/// the comment after every document lists them per field as `term@position`.
#[cfg(test)]
mod lucene_tokens {
    use super::*;

    fn rendered(tokens: &[crate::analysis::Token]) -> String {
        let mut position = -1_i64;
        let mut out = Vec::new();
        for token in tokens {
            position += i64::from(token.position_increment);
            out.push(format!("{}@{position}", token.term));
        }
        if out.is_empty() { "(no tokens)".to_owned() } else { out.join(" ") }
    }

    fn unescaped(comment: &str) -> String {
        let escape = regex::Regex::new(r"\\u([0-9a-fA-F]{4})|/len\d+").unwrap();
        escape
            .replace_all(comment, |found: &regex::Captures<'_>| {
                let code = found.get(1).and_then(|hex| u32::from_str_radix(hex.as_str(), 16).ok());
                code.and_then(char::from_u32).map(String::from).unwrap_or_default()
            })
            .into_owned()
    }

    #[rstest::rstest]
    #[case("08a-analyzers-stock.yaml")]
    #[case("08b-analyzers-custom.yaml")]
    #[case("08c-analyzers-fields.yaml")]
    #[case("08d-analyzers-synonyms.yaml")]
    fn documents_get_the_tokens_lucene_gives_them(#[case] file: &str) {
        let path = format!("{}/../../conformance/scenarios/{file}", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(path).unwrap();
        let scenarios: serde_json::Value = serde_norway::from_str(&text).unwrap();
        let document = regex::Regex::new(r"^\s*- (\{_id: .*\})\s+# (.*)$").unwrap();
        let mut failures: Vec<String> = Vec::new();
        // The autocomplete field type is not part of this tree.
        let unported = ["autocomplete"];
        let (mut checked, mut id, mut definition) = (0, String::new(), Definition::default());
        for line in text.lines() {
            if let Some(scenario) = line.trim_start().strip_prefix("- id: ") {
                id = scenario.to_owned();
                let found = scenarios["scenarios"].as_array().unwrap().iter().find(|s| s["id"] == id).unwrap();
                let index = &found["setup"]["indexes"][0]["definition"];
                definition = index
                    .as_object()
                    .map_or_else(Definition::default, |d| Definition::new(&Document::try_from(d.clone()).unwrap()).unwrap_or_default());
            }
            let Some(found) = document.captures(line).filter(|_| !unported.iter().any(|name| id.contains(name))) else { continue };
            let fields: serde_json::Value = serde_norway::from_str(&found[1]).unwrap();
            for expected in unescaped(&found[2]).split("; ") {
                let Some((name, tokens)) = expected.split_once(": ") else { continue };
                let (path, multi) = name.split_once('#').map_or((name, None), |(path, multi)| (path, Some(multi)));
                let (Some(text), Some(base)) = (fields[path].as_str(), definition.string(path)) else { continue };
                let Some(mapping) = multi.map_or(Some(base), |multi| base.multi.get(multi)) else { continue };
                checked += 1;
                let actual = rendered(&definition.analyzer(mapping).analyze(text));
                if actual != tokens {
                    failures.push(format!("{id} {name} {text:?}\n    lucene {tokens}\n    actual {actual}"));
                }
            }
        }
        assert!(failures.is_empty(), "{} of {checked} differ:\n{}", failures.len(), failures.join("\n"));
    }
}
