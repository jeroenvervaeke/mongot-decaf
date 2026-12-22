//! The checks of a definition that come after parsing and are reported with an error code.

use std::collections::{BTreeMap, BTreeSet};

use bson::Bson;
use heck::ToShoutySnakeCase;

use super::*;
use crate::bsonx::DocumentOr;

/// `maxEmbeddedDocumentsNestingLevel` when the configuration does not set it.
pub const DEFAULT_MAX_EMBEDDED_LAYERS: u32 = 5;

/// The step of the reference's create and update commands that rejects a definition. The steps
/// run in this order over all definitions of a command, and each has its own kind of reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    /// Building the internal definition: an `IllegalArgumentException`. Create answers without
    /// a code, update with `CommandFailed`.
    Construction,
    /// `BadValue`.
    Shape,
    /// `CommandFailed`.
    References,
}

const STOCK_ANALYZERS: &str = "standard stop simple whitespace keyword arabic armenian basque \
    bengali brazilian bulgarian catalan cjk chinese czech danish dutch english finnish french \
    galician german greek hindi hungarian indonesian irish italian japanese korean kuromoji \
    latvian lithuanian morfologik nori norwegian persian polish portuguese romanian russian \
    smartcn sorani spanish swedish thai turkish ukrainian";

const STORES_EVERYTHING: &str = "storedSource: true is not supported for vector indexes. Accepted \
    values are include, exclude, or false.";

/// Whether a sort field breaks a rule.
type Breaks<'a> = &'a dyn Fn(&String, &SortOptions) -> bool;

impl IndexDefinition {
    /// The checks of the definition of the index `name` on its own, with the message of the first that fails.
    /// Checks across the indexes of the catalog, such as unique names, are not made here.
    pub fn validate(&self, name: &str, max_embedded_layers: u32) -> Result<(), (Stage, String)> {
        let checks = match self {
            Self::Search(search) => vec![
                (Stage::Shape, too_deep(search, max_embedded_layers)),
                (Stage::Shape, sort_problem(search)),
                (Stage::Shape, embedding::auto_embed_problem(self, name)),
                (Stage::References, analyzer_problem(search)),
            ],
            Self::Vector(vector) => vec![
                (Stage::Construction, stores_everything(vector)),
                (Stage::Shape, embedding::auto_embed_problem(self, name)),
                (Stage::References, unmatched_nested_root(vector)),
            ],
        };
        let failed = checks.into_iter().find_map(|(stage, problem)| Some((stage, problem?)));
        failed.map_or(Ok(()), Err)
    }
}

fn stores_everything(vector: &VectorDefinition) -> Option<String> {
    let stored = vector.stored_source.as_ref()?;
    matches!(stored.0, DocumentOr::Other(true)).then(|| STORES_EVERYTHING.to_owned())
}

/// `nestedRoot` must be the path of a field or of a document that holds one.
fn unmatched_nested_root(vector: &VectorDefinition) -> Option<String> {
    let root = vector.nested_root.as_ref()?;
    let below = format!("{root}.");
    let matches = |field: &Typed<_>| field.path() == root || field.path().starts_with(&below);
    (!vector.fields.0.iter().any(matches))
        .then(|| format!("nestedRoot \"{root}\" does not match any vector field path in the index definition"))
}

fn too_deep(search: &SearchDefinition, max: u32) -> Option<String> {
    let mut layers = 0;
    walk(&search.mappings.fields, "", 0, &mut |_, field, around| {
        let embedded = field.0.0.iter().any(|t| matches!(t.0, FieldType::EmbeddedDocuments(_)));
        layers = layers.max(around + u32::from(embedded));
    });
    (layers > max).then(|| {
        format!(
            "defines {layers} layers of embeddedDocuments fields; indexes may nest a maximum of \
             {max} embeddedDocuments inside one another"
        )
    })
}

/// The first rule of `IndexSortValidator` that the sort breaks. Several paths are listed in the
/// order of the sort, not in the order of Java's hash set.
fn sort_problem(search: &SearchDefinition) -> Option<String> {
    let Sort(sort) = search.sort.as_ref()?;
    let mut defined: BTreeMap<String, &FieldDefinition> = BTreeMap::new();
    walk(&search.mappings.fields, "", 0, &mut |path, field, around| {
        if around == 0 {
            defined.insert(path, field);
        }
    });
    let rules: [(Breaks<'_>, &str); 3] = [
        (&|_, options| options.meta.is_some(), "Cannot sort on score for fields: [{}]"),
        (&|_, options| options.embedded_document.is_some(), "embeddedDocument is not supported on an index sort for fields: [{}]"),
        (&|path, _| !defined.contains_key(path), "Sort fields: [{}] are not statically defined"),
    ];
    for (breaks, message) in rules {
        let broken = sort.iter().filter(|(path, options)| breaks(path, options));
        let broken: Vec<&str> = broken.map(|(path, _)| path.as_str()).collect();
        if !broken.is_empty() {
            return Some(message.replace("{}", &broken.join(", ")));
        }
    }
    let unsortable = sort.keys().filter_map(|path| {
        let types: Vec<&str> = defined.get(path)?.0.0.iter().map(Typed::tag).collect();
        Some(format!("{path}=[{}]", unsortable_types(&types)?.join(", ")))
    });
    let unsortable: Vec<String> = unsortable.collect();
    (!unsortable.is_empty()).then(|| {
        format!(
            "Sort fields are not sortable: {{{}}}. Sortable types are: [BOOLEAN, DATE, NUMBER, \
             OBJECT_ID, TOKEN, UUID]",
            unsortable.join(", ")
        )
    })
}

/// The types that keep a field from being an index sort field, as Java enum constants. Next to
/// `token`, the `string` and `autocomplete` types do not count.
fn unsortable_types(types: &[&str]) -> Option<Vec<String>> {
    let has_token = types.contains(&"token");
    let counts = |t: &&str| !(has_token && matches!(*t, "string" | "autocomplete"));
    let sortable = |t: &&str| "boolean date number objectId token uuid".split(' ').any(|s| s == *t);
    let effective: Vec<&str> = types.iter().copied().filter(counts).collect();
    let unsortable = match effective.as_slice() {
        [] => types.to_vec(),
        all if all.iter().all(sortable) => return None,
        _ => effective,
    };
    Some(unsortable.into_iter().map(|t| t.to_shouty_snake_case()).collect())
}

/// Analyzers that are named but neither built in nor defined, then a synonym mapping that uses
/// an analyzer which only works as the base of a custom one.
fn analyzer_problem(search: &SearchDefinition) -> Option<String> {
    let mut written = bson::serialize_to_document(search).unwrap_or_default();
    for without_references in ["analyzers", "sort", "storedSource"] {
        written.remove(without_references);
    }
    let mut named = BTreeSet::new();
    analyzer_names(&Bson::Document(written), &mut named);
    let stock = |name: &str| {
        let language = name.strip_prefix("lucene.");
        language.is_some_and(|language| STOCK_ANALYZERS.split(' ').any(|stock| stock == language))
    };
    let custom = |name: &str| search.analyzers.iter().flat_map(|a| &a.0).any(|a| a.name.0 == name);
    named.retain(|name| !stock(name) && !custom(name));
    if !named.is_empty() {
        let undefined: Vec<String> = named.into_iter().collect();
        return Some(format!("references non-existent analyzers: {}", undefined.join(", ")));
    }
    let base_only = search.synonyms.iter().flatten().find(|s| s.analyzer.0 == "lucene.stop")?;
    Some(format!("synonym mapping {} references analyzer {}, which cannot be used on its own", base_only.name.0, base_only.analyzer.0))
}

/// Collects every `analyzer` and `searchAnalyzer` of a written definition: those of the index,
/// of string and autocomplete fields at any depth, of type sets and of synonym mappings.
fn analyzer_names(written: &Bson, named: &mut BTreeSet<String>) {
    match written {
        Bson::Document(document) => {
            for (key, value) in document {
                match value {
                    Bson::String(name) if key == "analyzer" || key == "searchAnalyzer" => {
                        named.insert(name.clone());
                    }
                    nested => analyzer_names(nested, named),
                }
            }
        }
        Bson::Array(items) => items.iter().for_each(|item| analyzer_names(item, named)),
        _ => {}
    }
}
