//! The materialized view of an auto-embedding index: a collection in `__mdb_internal_search`
//! with one document per source document, which holds the filter fields and the embeddings
//! (`MaterializedViewCollectionResolver`, `AutoEmbeddingDocumentUtils`). Java and Rust mongots
//! share these collections, so the name and the document form are the reference's.

use bson::oid::ObjectId;
use bson::{Bson, Document, doc};
use heck::ToShoutySnakeCase;
use mongodb::error::ErrorKind;
use mongodb::options::CollationCaseFirst;
use mongodb::results::CollectionSpecification;
use sha2::{Digest, Sha256};

use super::writer::text;
use crate::definition::{AUTO_EMBED_ROOT, AutoEmbed, AutoEmbedding, EmbedQuantization, get, set};
use crate::metrics::embedding::stored;
use crate::store::{DATABASE, Store, Stored};

/// `materializedViewNameFormatVersion` and `autoEmbeddingDefinitionVersion` of every index the
/// community commands create.
const NAME_SUFFIX: &str = "1-0";
const RESOLVER: &str = "embedding.materializedView.collectionResolver";
const NAMESPACE_EXISTS: i32 = 48;
const LOGGER: &str = "com.xgen.mongot.embedding.mongodb.MaterializedViewCollectionResolver";

/// The name of the view's collection: the index id, then a hash of what decides the embeddings,
/// so that a definition with other embeddings gets another view.
pub fn name(index_id: ObjectId, definition: &AutoEmbedding) -> String {
    let mut identity = String::new();
    for field in &definition.fields {
        let dimensions = field.num_dimensions.as_ref().map_or(0, |dimensions| dimensions.0);
        let quantization = format!("{:?}", field.quantization.unwrap_or(EmbedQuantization::Float)).to_shouty_snake_case();
        identity += &format!("{};{};{};{dimensions};{quantization}", field.path, field.model, field.modality.0);
    }
    let hash = hex::encode(Sha256::digest(identity));
    format!("{index_id}-{}-{NAME_SUFFIX}", hash.get(..32).unwrap_or_default())
}

/// The lowercase hex SHA-256 of an embedded text, by which a changed text is recognised.
pub fn text_hash(text: &str) -> String {
    hex::encode(Sha256::digest(text))
}

/// Makes sure the view's collection exists, with the collation of the source collection, and
/// returns its uuid.
pub async fn resolve(store: &Store, name: &str, source: (&str, &str)) -> Stored<String> {
    let find = |collections: Vec<CollectionSpecification>, name: &str| collections.into_iter().find(|c| c.name == name);
    if find(stored(RESOLVER, "getCollectionInfo", store.collections(DATABASE)).await?, name).is_none() {
        let source = find(stored(RESOLVER, "getCollectionInfos", store.collections(source.0)).await?, source.1);
        let database = store.database();
        let create = database.create_collection(name);
        // The reference copies neither `maxVariable` nor `caseFirst: off`.
        let collation = source.and_then(|source| source.options.collation).map(|mut collation| {
            collation.max_variable = None;
            collation.case_first = collation.case_first.filter(|first| !matches!(first, CollationCaseFirst::Off));
            collation
        });
        let created = match collation {
            Some(collation) => stored(RESOLVER, "createCollection", create.collation(collation).into_future()).await,
            None => stored(RESOLVER, "createCollection", create.into_future()).await,
        };
        match created {
            Err(e) if matches!(*e.kind, ErrorKind::Command(ref error) if error.code == NAMESPACE_EXISTS) => {
                crate::info!(LOGGER, "MatView collection already exists, skipping creation", "collectionName" => name, "database" => DATABASE);
            }
            other => other?,
        }
    }
    let created = find(stored(RESOLVER, "getCollectionInfo", store.collections(DATABASE)).await?, name).and_then(|view| view.info.uuid);
    let uuid = created.and_then(|uuid| uuid.to_uuid().ok()).map(|uuid| uuid.to_string());
    Ok(uuid.unwrap_or_default())
}

/// What the lease says about the view's collection.
pub fn metadata(name: &str, uuid: &str, definition: &AutoEmbedding) -> Document {
    let paths = definition.fields.iter().map(|field| (field.path.clone(), Bson::from(format!("{AUTO_EMBED_ROOT}.{}", field.path))));
    let schema = doc! {"schemaFieldMapping": paths.collect::<Document>(), "mvMetadataSchemaVersion": 1_i64};
    doc! {"mvSchemaMetadata": schema, "collectionUuid": uuid, "collectionName": name}
}

/// The view document of a source document, without its `_id`. `embeddings` holds, for the
/// autoEmbed paths whose text is not empty, the text and its embedding.
pub fn document(source: &Document, definition: &AutoEmbedding, embeddings: &[(&str, &str, Bson)]) -> Document {
    let mut view = definition.copy(source);
    for (path, text, vector) in embeddings {
        set(&mut view, &format!("{AUTO_EMBED_ROOT}.{path}"), vector.clone());
        set(&mut view, &format!("{AUTO_EMBED_ROOT}._hash.{path}"), text_hash(text).into());
    }
    view
}

/// The `$set` of an update that changed only some texts, or only copied fields: the copied
/// fields, and the embedding and the hash of each new text under its dotted path
/// (`buildPartialEmbedUpdateSetBody`).
pub fn partial(source: &Document, definition: &AutoEmbedding, embeddings: &[(&str, &str, Bson)]) -> Document {
    let mut set = definition.copy(source);
    for (path, text, vector) in embeddings {
        set.insert(format!("{AUTO_EMBED_ROOT}.{path}"), vector.clone());
        set.insert(format!("{AUTO_EMBED_ROOT}._hash.{path}"), text_hash(text));
    }
    set
}

/// `compareDocuments`: whether the stored view document `stored` is what `source` makes, so the
/// scan leaves it as it is. Otherwise it is replaced, and the embeddings of unchanged texts are
/// used again. Fields that the definition no longer copies make it stale too.
pub fn is_current(source: &Document, stored: &Document, definition: &AutoEmbedding) -> bool {
    let is_embedded = |field: &AutoEmbed| stored_hash(stored, &field.path) == text(source, field).map(text_hash).as_deref();
    let mut copied = stored.clone();
    copied.remove("_id");
    copied.remove(AUTO_EMBED_ROOT);
    !stored.is_empty() && definition.fields.iter().all(is_embedded) && copied == definition.copy(source)
}

/// The hash of the text that the view document `view` holds an embedding of at `path`.
pub fn stored_hash<'a>(view: &'a Document, path: &str) -> Option<&'a str> {
    get(view, &format!("{AUTO_EMBED_ROOT}._hash.{path}"))?.as_str()
}

/// The embedding that the view document `view` holds of the text at `path`.
pub fn embedding<'a>(view: &'a Document, path: &str) -> Option<&'a Bson> {
    get(view, &format!("{AUTO_EMBED_ROOT}.{path}"))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::bsonx::Context;
    use crate::definition::{self, IndexKind};

    fn definition(dimensions: i32) -> AutoEmbedding {
        crate::models::register();
        let embed = doc! {"type": "autoEmbed", "path": "description", "model": "Voyage-4", "modality": "TEXT", "numDimensions": dimensions, "similarity": "euclidean"};
        let fields = doc! {"fields": [embed, {"type": "filter", "path": "category"}, {"type": "filter", "path": "seller.name"}]};
        definition::parse(IndexKind::VectorSearch, &fields, &Context::root()).unwrap().auto_embedding().unwrap()
    }

    #[rstest]
    #[case(256, "5eb1c7716802069b19eb3fcd56e82386")]
    #[case(512, "24f7e37beb0dafd61792de2af0e7eda7")]
    #[case(1024, "88f8d1d48c2cccef55e9848d8ce6f1e1")]
    fn the_collection_name_hashes_what_decides_the_embeddings(#[case] dimensions: i32, #[case] hash: &str) {
        let id = ObjectId::parse_str("65a0000000000000000000a1").unwrap();
        assert_eq!(name(id, &definition(dimensions)), format!("65a0000000000000000000a1-{hash}-1-0"));
    }

    #[rstest]
    #[case::the_same(doc! {}, doc! {}, true)]
    #[case::another_text(doc! {"description": "a blue bicycle"}, doc! {}, false)]
    #[case::no_text(doc! {"description": ""}, doc! {}, false)]
    #[case::another_filter(doc! {"category": "car"}, doc! {}, false)]
    #[case::an_uncopied_field(doc! {"other": false}, doc! {}, true)]
    #[case::a_field_no_longer_copied(doc! {}, doc! {"stale": 1}, false)]
    fn a_stored_view_document_is_current_when_its_texts_and_copied_fields_are(
        #[case] in_source: Document,
        #[case] in_stored: Document,
        #[case] current: bool,
    ) {
        let mut source =
            doc! {"_id": 1, "description": "a red bicycle", "category": "bike", "seller": {"name": "s", "id": 7}, "other": true};
        let mut stored = document(&source, &definition(256), &[("description", "a red bicycle", Bson::Int32(0))]);
        stored.insert("_id", 1);
        source.extend(in_source);
        stored.extend(in_stored);
        assert_eq!(is_current(&source, &stored, &definition(256)), current);
        let bare = doc! {"_id": 2};
        assert!(!is_current(&bare, &Document::new(), &definition(256)), "a document the view does not have is written");
    }

    #[test]
    fn a_view_document_holds_filters_embeddings_and_text_hashes() {
        let source = doc! {"_id": 1, "description": "a red bicycle", "category": "bike", "seller": {"name": "s", "id": 7}, "other": true};
        let vector = Bson::Int32(0);
        let view = document(&source, &definition(256), &[("description", "a red bicycle", vector.clone())]);
        let hash = "1191409152a26c2e3a7b6e7e0fc0f0dbc04a0c2aef096f8e20239abd84a7c3c6";
        let expected = doc! {"category": "bike", "seller": {"name": "s"}, "_autoEmbed": {"description": vector.clone(), "_hash": {"description": hash}}};
        assert_eq!(view, expected);
        assert_eq!(stored_hash(&view, "description"), Some(hash));
        assert_eq!(document(&source, &definition(256), &[]), doc! {"category": "bike", "seller": {"name": "s"}});
        let set = partial(&source, &definition(256), &[("description", "a red bicycle", vector.clone())]);
        let expected =
            doc! {"category": "bike", "seller": {"name": "s"}, "_autoEmbed.description": vector, "_autoEmbed._hash.description": hash};
        assert_eq!(set, expected);
    }
}
