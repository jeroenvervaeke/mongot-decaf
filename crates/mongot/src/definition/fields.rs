//! `mappings` of a search index: which fields are indexed, and as which types.

use std::collections::{BTreeMap, BTreeSet};

use bson::Document;
use serde::{Deserialize, Serialize};

use heck::ToShoutySnakeCase;

use super::rules::{Bounded, Check, NonEmpty, NonEmptyList, NotBlank, Positive, Typed, model, repeats, rule, yes};
use super::vector::VectorSimilarity;
use crate::bsonx::{DocumentOr, OneOrMany};

/// `dynamic`: whether fields without a definition are indexed (`Other`), or the entry of
/// `typeSets` whose types they are indexed as (`Document`).
pub type Dynamic = DocumentOr<bool, TypeSetName>;

model! {
    /// One way a field is indexed. A type that is kept as a `Document` is not modelled: it is
    /// stored and shown as the user wrote it. A name with `~` is deprecated: it is accepted,
    /// and errors do not list it.
    pub enum FieldType {
        Autocomplete(Autocomplete),
        AutoEmbed(Document),
        Boolean,
        Date,
        #[serde(rename(deserialize = "~dateFacet"))]
        DateFacet,
        Document(DocumentField),
        EmbeddedDocuments(EmbeddedDocuments),
        Geo(Geo),
        KnnVector(KnnVector),
        Number(NumericOptions),
        #[serde(rename(deserialize = "~numberFacet"))]
        NumberFacet(NumericOptions),
        ObjectId,
        #[serde(rename(deserialize = "~sortableDateBetaV1"))]
        SortableDateBetaV1,
        #[serde(rename(deserialize = "~sortableNumberBetaV1"))]
        SortableNumberBetaV1,
        #[serde(rename(deserialize = "~sortableStringBetaV1"))]
        SortableStringBetaV1,
        String(StringField),
        #[serde(rename(deserialize = "~stringFacet"))]
        StringFacet,
        Token(Token),
        Uuid,
        Vector(Document),
    }

    pub struct TypeSetName { pub type_set: NotBlank }

    /// `mappings`, and a field of type `document`.
    pub struct DocumentField {
        #[serde(default)]
        pub dynamic: Dynamic,
        #[serde(default)]
        pub fields: BTreeMap<String, FieldDefinition>,
    }

    pub struct EmbeddedDocuments {
        #[serde(default)]
        pub dynamic: Dynamic,
        #[serde(default)]
        pub fields: BTreeMap<String, FieldDefinition>,
        pub stored_source: Option<StoredSource>,
    }

    #[derive(Default, Copy, Eq, PartialOrd)]
    pub enum IndexOptions { Docs, Freqs, Positions, #[default] Offsets }

    #[derive(Default, Copy, Eq)]
    pub enum Norms { #[default] Include, Omit }

    pub enum SimilarityType { Bm25, StableTfl, Boolean }

    #[derive(Default)]
    #[expect(clippy::enum_variant_names, reason = "the names of the reference")]
    pub enum Tokenization { #[default] EdgeGram, NGram, RightEdgeGram }

    pub enum Normalizer { None, Lowercase }

    #[derive(Default)]
    pub enum Representation { Int64, #[default] Double }

    pub struct Similarity {
        #[serde(rename = "type")]
        pub kind: SimilarityType,
    }

    #[derive(Default)]
    pub struct StringField {
        pub analyzer: Option<NonEmpty>,
        pub search_analyzer: Option<NonEmpty>,
        pub similarity: Option<Similarity>,
        pub ignore_above: Option<Positive>,
        #[serde(default)]
        pub index_options: IndexOptions,
        #[serde(default = "yes")]
        pub store: bool,
        #[serde(default)]
        pub norms: Norms,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        pub multi: BTreeMap<String, Multi>,
    }

    /// Both gram sizes have a value once the field is read: 2 and 15 when not given.
    pub struct Autocomplete {
        pub min_grams: Option<Positive>,
        pub max_grams: Option<Positive>,
        #[serde(default = "yes")]
        pub fold_diacritics: bool,
        #[serde(default)]
        pub tokenization: Tokenization,
        pub analyzer: Option<String>,
        pub similarity: Option<Similarity>,
    }

    pub struct Token { pub normalizer: Option<Normalizer> }

    /// The options of `number` and `numberFacet`.
    pub struct NumericOptions {
        #[serde(default)]
        pub representation: Representation,
        #[serde(default = "yes")]
        pub index_doubles: bool,
        #[serde(default = "yes")]
        pub index_integers: bool,
    }

    pub struct Geo {
        #[serde(default)]
        pub index_shapes: bool,
    }

    pub struct KnnVector {
        pub dimensions: Bounded<1, 8192>,
        pub similarity: VectorSimilarity,
    }

    /// One entry of `typeSets`: the types that `dynamic: {typeSet}` indexes a field as.
    pub struct TypeSet {
        pub name: NotBlank,
        pub types: TypeSetTypes,
    }

    /// The document form of `storedSource`: the paths to keep, or the paths to leave out.
    pub struct StoredPaths {
        pub include: Option<NonEmptyList<NotBlank>>,
        pub exclude: Option<NonEmptyList<NotBlank>>,
    }
}

rule!(
    /// `storedSource`: which parts of a document the index keeps for `returnStoredSource`.
    /// `false`, the default, keeps nothing and `true` everything.
    StoredSource(DocumentOr<bool, StoredPaths> = "DocumentOr<bool, StoredPaths>"),
    stored => match stored {
        DocumentOr::Other(_) => None,
        DocumentOr::Document(paths) => match (&paths.include, &paths.exclude) {
            (Some(_), Some(_)) => Some("only one of [include, exclude] may be present"),
            (None, None) => Some("one of [include, exclude] must be present"),
            (Some(paths), None) | (None, Some(paths)) => collision(&paths.0),
        },
    }
);
rule!(
    /// The `types` of a typeSet: one definition per type, of types that a typeSet can hold
    /// (`TypeSetDefinition.Fields.TYPES`, whose checks run in this order).
    TypeSetTypes(Vec<Typed<FieldType>> = "Vec<Typed<FieldType>>"),
    types => {
        let disallowed: Vec<String> = types.iter().map(Typed::tag).filter(|tag| NOT_IN_TYPE_SET.split(' ').any(|name| name == *tag)).map(|tag| tag.to_shouty_snake_case()).collect();
        if repeats(types.iter().map(Typed::tag)) {
            Some("cannot contain elements with the same type".to_owned())
        } else if !disallowed.is_empty() {
            Some(format!("The following field type definitions are disallowed in a typeSet definition: [{}]", disallowed.join(", ")))
        } else {
            types.is_empty().then(|| "cannot be empty".to_owned())
        }
    }
);

/// The types that `TypeSetDefinition.isInvalidForTypeSet` refuses.
const NOT_IN_TYPE_SET: &str = "autoEmbed dateFacet document embeddedDocuments vector knnVector numberFacet sortableDateBetaV1 \
                               sortableNumberBetaV1 sortableStringBetaV1 stringFacet";

rule!(
    /// An alternative analysis of a string field: a string definition without its own `multi`.
    Multi(Typed<FieldType> = "Typed<FieldType>"),
    definition => match &definition.0 {
        FieldType::String(string) if string.multi.is_empty() => None,
        FieldType::String(_) => Some("multi definition cannot contain nested multi definition"),
        _ => Some("multi definition must be string field"),
    }
);

/// The types in the order the reference writes them.
const TYPE_ORDER: &str = "autocomplete boolean date dateFacet document embeddedDocuments geo \
    autoEmbed vector knnVector number numberFacet objectId sortableDateBetaV1 \
    sortableNumberBetaV1 sortableStringBetaV1 string stringFacet token uuid";

/// Types of which a field may have only one, with the error for having more.
const EXCLUSIVE_TYPES: [(&str, &str); 3] = [
    (
        "sortableDateBetaV1 sortableNumberBetaV1 sortableStringBetaV1",
        "can only define one of [sortableDateBetaV1, sortableNumberBetaV1, sortableStringBetaV1]",
    ),
    ("autoEmbed knnVector vector", "can only define one of [autoEmbed, knnVector, vector]"),
    ("sortableStringBetaV1 token", "Can only define one of [SortableStringBetaV1, Token]"),
];

/// Everything defined for one field name: at most one definition per type.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "Option<OneOrMany<Typed<FieldType>>>")]
pub struct FieldDefinition(pub OneOrMany<Typed<FieldType>>);

impl TryFrom<Option<OneOrMany<Typed<FieldType>>>> for FieldDefinition {
    type Error = String;

    fn try_from(types: Option<OneOrMany<Typed<FieldType>>>) -> Result<Self, String> {
        let mut types = types.ok_or("cannot be null")?;
        types.0.sort_by_key(|t| TYPE_ORDER.split(' ').position(|name| name == t.tag()));
        let tags: Vec<&str> = types.0.iter().map(Typed::tag).collect();
        let named = |names: &str, tag: &str| names.split(' ').any(|name| name == tag);
        let count = |names: &str| tags.iter().filter(|tag| named(names, tag)).count();
        if let Some(twice) = tags.iter().find(|tag| count(tag) > 1) {
            let problem = format!("field contained multiple \"[{twice}]\" type definitions");
            return Err(problem);
        }
        match EXCLUSIVE_TYPES.iter().find(|(names, _)| count(names) > 1) {
            Some((_, problem)) => Err((*problem).to_owned()),
            None => Ok(Self(types)),
        }
    }
}

impl Check for FieldType {
    fn check(&mut self) -> Result<(), String> {
        match self {
            Self::Autocomplete(autocomplete) => {
                let problem = match (&autocomplete.min_grams, &autocomplete.max_grams) {
                    (Some(_), Some(_)) => "minGrams cannot be greater than maxGrams",
                    (Some(_), None) => "minGrams must be less than or equal to the default maxGrams value of 15",
                    (None, _) => "maxGrams must be greater than or equal to the default minGrams value of 2",
                };
                let min = autocomplete.min_grams.get_or_insert(Positive(2)).0;
                let max = autocomplete.max_grams.get_or_insert(Positive(15)).0;
                (min <= max).then_some(()).ok_or_else(|| problem.to_owned())
            }
            Self::Number(options) | Self::NumberFacet(options) if !options.index_doubles && !options.index_integers => {
                Err("indexDoubles and indexIntegers may not both be false".to_owned())
            }
            _ => Ok(()),
        }
    }
}

/// Calls `visit` for every field at any depth below `fields` with its dotted path, its
/// definition and the number of `embeddedDocuments` fields it is inside of.
pub fn walk<'a>(
    fields: &'a BTreeMap<String, FieldDefinition>,
    prefix: &str,
    layers: u32,
    visit: &mut impl FnMut(String, &'a FieldDefinition, u32),
) {
    for (name, field) in fields {
        let path = format!("{prefix}{name}");
        let below = format!("{path}.");
        for field_type in &field.0.0 {
            match &field_type.0 {
                FieldType::Document(document) => walk(&document.fields, &below, layers, visit),
                FieldType::EmbeddedDocuments(embedded) => walk(&embedded.fields, &below, layers + 1, visit),
                _ => {}
            }
        }
        visit(path, field, layers);
    }
}

/// The names of `typeSets` that mappings refer to (`SearchIndexDefinition.validateTypeSetReferences`).
pub fn used_type_sets(mappings: &DocumentField) -> BTreeSet<&str> {
    let mut used = vec![&mappings.dynamic];
    walk(&mappings.fields, "", 0, &mut |_, field, _| {
        used.extend(field.0.0.iter().filter_map(|kind| match &kind.0 {
            FieldType::Document(document) => Some(&document.dynamic),
            FieldType::EmbeddedDocuments(embedded) => Some(&embedded.dynamic),
            _ => None,
        }));
    });
    used.into_iter().filter_map(|dynamic| if let DocumentOr::Document(named) = dynamic { Some(&*named.type_set.0) } else { None }).collect()
}

/// A path may not be stored both as a value and as the parent of another stored path.
fn collision(paths: &[NotBlank]) -> Option<&'static str> {
    let is_parent = |path: &NotBlank| paths.iter().any(|other| other.0.starts_with(&format!("{}.", path.0)));
    paths.iter().any(is_parent).then_some("path collision is not allowed")
}
