//! What a definition says about the materialized view of an auto-embedding index: the fields to
//! embed and the fields to copy (`AutoEmbedFieldMappingCreator`).

use bson::{Bson, Document};

use super::{
    AutoEmbed, Bounded, Dynamic, EmbedQuantization, FieldType, IndexDefinition, Modality, SearchDefinition, VectorDefinition, VectorField,
    VectorSimilarity, walk,
};
use crate::bsonx::DocumentOr;
use crate::models;

/// The field of a materialized view document that holds the embeddings. Users cannot map it.
pub const AUTO_EMBED_ROOT: &str = "_autoEmbed";

/// What a materialized view holds of every source document.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AutoEmbedding {
    /// The fields to embed, sorted by path.
    pub fields: Vec<AutoEmbed>,
    /// The paths that are copied with everything below them.
    copied: Vec<String>,
    /// The paths that are only embedded: their text is not copied.
    embedded_only: Vec<String>,
    /// The `nestedRoot` of a vector index.
    pub nested_root: Option<String>,
    /// The paths a search index maps as `document` or `embeddedDocuments`, outside of any
    /// `embeddedDocuments`.
    pub documents: Vec<String>,
}

impl IndexDefinition {
    /// The materialized view of the index, if it has autoEmbed fields.
    pub fn auto_embedding(&self) -> Option<AutoEmbedding> {
        let mut embedding = match self {
            Self::Vector(vector) => AutoEmbedding::of_vectors(vector),
            Self::Search(search) => AutoEmbedding::of_search(search),
        };
        embedding.fields.sort_by(|a, b| a.path.cmp(&b.path));
        (!embedding.fields.is_empty()).then_some(embedding)
    }
}

impl IndexDefinition {
    /// The `text` fields of a vector index. They are embedded as autoEmbed fields are, but mongot
    /// keeps the embeddings in the index and not in a materialized view.
    pub fn text_fields(&self) -> Vec<AutoEmbed> {
        let Self::Vector(vector) = self else {
            return Vec::new();
        };
        let texts = vector.fields.0.iter().filter_map(|field| match &field.0 {
            VectorField::Text(options) => Some(options),
            _ => None,
        });
        let field = |options: &bson::Document| AutoEmbed {
            path: options.get_str("path").unwrap_or_default().to_owned(),
            model: options.get_str("model").unwrap_or("voyage-3-large").to_lowercase(),
            modality: Modality("text".to_owned()),
            indexing_method: Default::default(),
            hnsw_options: None,
            num_dimensions: Some(Bounded(models::OUTPUT_DIMENSIONS)),
            quantization: Some(EmbedQuantization::Float),
            similarity: options
                .get("similarity")
                .and_then(|similarity| bson::deserialize_from_bson(similarity.clone()).ok())
                .or(Some(VectorSimilarity::Euclidean)),
        };
        texts.map(field).collect()
    }
}

/// What `AutoEmbeddingIndexValidator` rejects in the definition of the index `name` with
/// autoEmbed fields.
pub(super) fn auto_embed_problem(definition: &IndexDefinition, name: &str) -> Option<String> {
    let is = |wanted: fn(&VectorField) -> bool| match definition {
        IndexDefinition::Vector(vector) => vector.fields.0.iter().any(|field| wanted(&field.0)),
        IndexDefinition::Search(_) => false,
    };
    let embedded = definition.auto_embedding().map(|embedding| embedding.fields).unwrap_or_default();
    let texts = definition.text_fields();
    if embedded.is_empty() && texts.is_empty() {
        return None;
    }
    let mut unknown: Vec<&str> = embedded.iter().chain(&texts).map(|e| e.model.as_str()).filter(|m| models::find(m).is_none()).collect();
    unknown.dedup();
    if !unknown.is_empty() {
        let (unknown, supported) = (unknown.join(", "), models::supported());
        return Some(format!("The following embedding model(s) are not supported: {unknown}. Supported models: {supported}."));
    }
    let shape = match definition {
        IndexDefinition::Vector(vector) => reserved("Vector auto-embedding filter", vector.filter_paths()).or_else(|| {
            let mixes = is(|field| matches!(field, VectorField::Vector(_)));
            mixes.then(|| "Index cannot mix regular vector fields with auto-embedding fields. Please use either pre-computed embeddings or auto-embedding, but not both in the same index.".to_owned())
        }),
        IndexDefinition::Search(search) => reserved("Search auto-embedding mapping", search.mappings.fields.keys().map(String::as_str))
            .or_else(|| auto_embed_conflict(search))
            .or_else(|| unservable(search, name)),
    };
    shape.or_else(|| {
        embedded.iter().find_map(|embed| {
            let dimensions = embed.num_dimensions.as_ref()?.0;
            let (path, model, supported) = (&embed.path, &embed.model, models::SUPPORTED_DIMENSIONS);
            (!supported.contains(&dimensions)).then(|| {
                format!("numDimensions {dimensions} for autoEmbed path \"{path}\" is not supported by model {model}. Supported values: {supported:?}.")
            })
        })
    })
}

/// The paths that only materialized views may use.
fn reserved<'a>(what: &str, paths: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut reserved: Vec<&str> = paths.filter(|path| path.split('.').next() == Some(AUTO_EMBED_ROOT)).collect();
    reserved.sort_unstable();
    let paths = reserved.join(", ");
    (!reserved.is_empty()).then(|| {
        format!(
            "{what} path(s) [{paths}] are invalid because \"_autoEmbed\" is reserved for internal auto-embedding materialized-view fields"
        )
    })
}

/// A field cannot be both a document-shaped value and the source of a generated vector
/// (SearchIndexDefinition.java:795-859). Below `embeddedDocuments` the parser has rejected
/// `autoEmbed` already.
pub(super) fn auto_embed_conflict(search: &SearchDefinition) -> Option<String> {
    let mut conflicts = Vec::new();
    walk(&search.mappings.fields, "", 0, &mut |path, field, _| {
        let has = |is: fn(&FieldType) -> bool| field.0.0.iter().any(|kind| is(&kind.0));
        let is_shaped = has(|kind| matches!(kind, FieldType::Geo(_) | FieldType::Document(_) | FieldType::EmbeddedDocuments(_)));
        if is_shaped && has(|kind| matches!(kind, FieldType::AutoEmbed(_))) {
            conflicts.push(path);
        }
    });
    let paths = conflicts.join(", ");
    (!conflicts.is_empty()).then(|| {
        format!("autoEmbed path(s) [{paths}] conflict with a document-shaped mapping: document, embeddedDocuments, and geo fields cannot be autoEmbed sources")
    })
}

/// What an index that is built from a materialized view cannot have.
fn unservable(search: &SearchDefinition, name: &str) -> Option<String> {
    let mut dynamic = is_enabled(&search.mappings.dynamic);
    walk(&search.mappings.fields, "", 0, &mut |_, field, _| {
        dynamic |= field.0.0.iter().any(|kind| match &kind.0 {
            FieldType::Document(document) => is_enabled(&document.dynamic),
            FieldType::EmbeddedDocuments(embedded) => is_enabled(&embedded.dynamic),
            _ => false,
        });
    });
    if dynamic {
        return Some(format!(
            "Search index: {name} cannot use dynamic mappings at any level when it contains an autoEmbed field. Set dynamic to false or omit it."
        ));
    }
    let stored = search.stored_source.as_ref().is_some_and(|stored| !matches!(stored.0, DocumentOr::Other(false)));
    stored.then(|| format!("Search index: {name} cannot use storedSource when it contains an autoEmbed field. Stored source is not yet compatible with automated embedding; remove storedSource or the autoEmbed field."))
}

/// Whether a mapping indexes fields without a definition.
fn is_enabled(dynamic: &Dynamic) -> bool {
    !matches!(dynamic, DocumentOr::Other(false))
}

impl AutoEmbedding {
    fn of_vectors(definition: &VectorDefinition) -> Self {
        let (mut fields, mut copied) = (Vec::new(), Vec::new());
        for field in &definition.fields.0 {
            match &field.0 {
                VectorField::AutoEmbed(embed) => fields.push(embed.clone()),
                VectorField::Filter(filter) => copied.push(filter.path.clone()),
                VectorField::Vector(_) | VectorField::Text(_) | VectorField::EmbeddedDocuments(_) => {}
            }
        }
        Self { fields, copied, nested_root: definition.nested_root.clone(), ..Self::default() }
    }

    fn of_search(definition: &SearchDefinition) -> Self {
        let (mut fields, mut copied, mut embedded_only, mut documents) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        walk(&definition.mappings.fields, "", 0, &mut |path, field, layers| {
            let mut others = false;
            for kind in &field.0.0 {
                match &kind.0 {
                    FieldType::AutoEmbed(options) => fields.extend(AutoEmbed::at(&path, options)),
                    FieldType::Document(_) => {}
                    _ => others = true,
                }
            }
            if layers == 0 && field.0.0.iter().any(|kind| matches!(kind.0, FieldType::Document(_) | FieldType::EmbeddedDocuments(_))) {
                documents.push(path.clone());
            }
            if others {
                copied.push(path);
            } else if fields.last().is_some_and(|embed| embed.path == path) {
                embedded_only.push(path);
            }
        });
        Self { fields, copied, embedded_only, nested_root: None, documents }
    }

    /// Whether a view of `other` holds what this one holds: views of one name embed the same.
    pub fn holds_the_same(&self, other: &Self) -> bool {
        self.copied == other.copied && self.embedded_only == other.embedded_only
    }

    /// The paths that are copied with everything below them.
    pub fn copied(&self) -> &[String] {
        &self.copied
    }

    pub fn field(&self, path: &str) -> Option<&AutoEmbed> {
        self.fields.iter().find(|field| field.path == path)
    }

    /// Whether the text at `path` is embedded and not kept in any other way.
    pub fn only_embeds(&self, path: &str) -> bool {
        self.embedded_only.iter().any(|embedded| embedded == path)
    }

    /// Whether `path` is a document whose only fields are embedded, which the view leaves out.
    pub fn empties(&self, path: &str) -> bool {
        let below = |other: &String| other == path || other.strip_prefix(path).is_some_and(|rest| rest.starts_with('.'));
        self.embedded_only.iter().any(below) && !self.copied.iter().any(below)
    }

    /// The fields of a source document that are copied, without its `_id`.
    pub fn copy(&self, source: &Document) -> Document {
        let mut copy = Document::new();
        for path in &self.copied {
            if let Some(value) = get(source, path) {
                set(&mut copy, path, value.clone());
            }
        }
        copy
    }
}

/// The value at a dotted path.
pub fn get<'a>(document: &'a Document, path: &str) -> Option<&'a Bson> {
    match path.split_once('.') {
        Some((first, rest)) => get(document.get_document(first).ok()?, rest),
        None => document.get(path),
    }
}

/// Puts a value at a dotted path and makes the documents on the way.
pub fn set(document: &mut Document, path: &str, value: Bson) {
    match path.split_once('.') {
        Some((first, rest)) => {
            let child = document.entry(first.to_owned()).or_insert_with(|| Bson::Document(Document::new()));
            if let Bson::Document(child) = child {
                set(child, rest, value);
            }
        }
        None => drop(document.insert(path, value)),
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;
    use rstest::rstest;

    use super::*;
    use crate::definition::{IndexKind, parse_stored};

    fn embedding(mappings: Document) -> AutoEmbedding {
        parse_stored(IndexKind::Search, &doc! {"mappings": mappings}).unwrap().auto_embedding().unwrap()
    }

    fn embed() -> Document {
        doc! {"type": "autoEmbed", "model": "voyage-4", "modality": "text", "numDimensions": 256, "similarity": "euclidean", "quantization": "float"}
    }

    #[rstest]
    #[case::declared_fields(doc! {"fields": {"a": embed(), "b": {"type": "token"}, "m": {"type": "document", "fields": {"n": embed()}}}}, doc! {"b": 2})]
    #[case::a_field_with_two_types(doc! {"fields": {"a": [embed(), {"type": "string"}]}}, doc! {"a": 1})]
    #[case::a_nested_field(doc! {"fields": {"a": embed(), "m": {"type": "document", "fields": {"o": {"type": "number"}}}}}, doc! {"m": {"o": 4}})]
    fn a_view_copies_what_the_index_reads_besides_the_embeddings(#[case] mappings: Document, #[case] copy: Document) {
        let source = doc! {"_id": 0, "a": 1, "b": 2, "m": {"n": 3, "o": 4}};
        assert_eq!(embedding(mappings).copy(&source), copy);
    }

    #[test]
    fn a_document_with_only_embedded_fields_is_left_out() {
        let embedding = embedding(doc! {"fields": {"m": {"type": "document", "fields": {"n": embed()}}, "b": {"type": "token"}}});
        assert!(embedding.empties("m") && !embedding.empties("b") && embedding.only_embeds("m.n"));
    }
}
