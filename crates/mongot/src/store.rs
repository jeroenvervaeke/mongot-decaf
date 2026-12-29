//! The metadata collections in `__mdb_internal_search` on mongod.

use bson::{Document, RawDocumentBuf, doc};
use futures::TryStreamExt;
use mongodb::Collection;
use mongodb::error::{ErrorKind, WriteFailure};
use mongodb::options::{CollectionOptions, ReadPreference, SelectionCriteria, WriteConcern};
use mongodb::results::CollectionSpecification;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::metrics::metadata::timed;
use crate::model::{CatalogEntry, ServerState};
use crate::stored::{StoredDefinition, UnknownFields};

pub const DATABASE: &str = "__mdb_internal_search";
pub const CATALOG: &str = "indexCatalog";
/// The collections whose requests are measured as those of the metadata service.
const METADATA: [&str; 3] = [CATALOG, STATS, SERVERS];
const STATS: &str = "indexStats";
const SERVERS: &str = "serverState";
/// A server that sent no heartbeat for this long is gone.
const SERVER_EXPIRY_MILLIS: i64 = 2 * 60 * 60 * 1000;

/// A read or write of the metadata collections failed. The text is the driver's.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct MetadataError(String, Option<i32>);

impl MetadataError {
    /// `MongoDbMetadataClient`: no member to ask, so nothing can be read.
    pub fn unavailable(action: &str) -> Self {
        Self(format!("mongod unavailable, cannot {action}"), None)
    }

    /// The error code of mongod, if it sent one.
    pub fn code(&self) -> Option<i32> {
        self.1
    }
}

impl From<mongodb::error::Error> for MetadataError {
    fn from(error: mongodb::error::Error) -> Self {
        let code = match error.kind.as_ref() {
            ErrorKind::Command(command) => Some(command.code),
            ErrorKind::Write(WriteFailure::WriteError(write)) => Some(write.code),
            _ => None,
        };
        Self(crate::mongod::describe(&error), code)
    }
}

impl From<bson::error::Error> for MetadataError {
    fn from(error: bson::error::Error) -> Self {
        Self(error.to_string(), None)
    }
}

pub type Stored<T> = Result<T, MetadataError>;

/// The index catalog, the index stats and the server state. Single-row writes go straight to
/// the collections, which write with `w: majority` and read from the primary.
#[derive(Debug, Clone)]
pub struct Store {
    client: mongodb::Client,
    pub catalog: Collection<Document>,
    pub stats: Collection<Document>,
    pub servers: Collection<Document>,
}

impl Store {
    pub fn new(client: &mongodb::Client) -> Self {
        let options = CollectionOptions::builder()
            .write_concern(WriteConcern::majority())
            .selection_criteria(SelectionCriteria::ReadPreference(ReadPreference::Primary))
            .build();
        let database = client.database(DATABASE);
        let collection = |name| database.collection_with_options(name, options.clone());
        Self { client: client.clone(), catalog: collection(CATALOG), stats: collection(STATS), servers: collection(SERVERS) }
    }

    /// The catalog rows of one collection, or all of them.
    pub async fn catalog_of(&self, collection: Option<bson::Uuid>) -> Stored<Vec<CatalogEntry>> {
        let filter = collection.map(|uuid| doc! {"_id.collectionUuid": uuid});
        rows(&self.catalog, filter.unwrap_or_default()).await
    }

    /// The catalog rows whose definition this mongot can read.
    pub async fn readable_catalog(&self) -> Stored<Vec<CatalogEntry>> {
        let mut entries = self.catalog_of(None).await?;
        entries.retain(|e| StoredDefinition::parse(&e.definition, UnknownFields::Reject).is_ok());
        Ok(entries)
    }

    /// The servers that sent a heartbeat in the last two hours and did not shut down.
    pub async fn active_servers(&self) -> Stored<Vec<ServerState>> {
        let alive = doc! {"lastHeartbeatTs": {"$gt": server_expiry()}};
        let running = doc! {"$or": [{"shutdown": false}, {"shutdown": null}]};
        rows(&self.servers, doc! {"$and": [alive, running]}).await
    }

    /// The collections and views of a user database.
    pub async fn collections(&self, database: &str) -> Stored<Vec<CollectionSpecification>> {
        Ok(crate::mongod::collections(&self.client, database).await?)
    }

    /// Runs a command on the metadata database, for what the driver's typed calls cannot send:
    /// several statements in one `update` or `delete`, and the `background` index option.
    pub async fn run(&self, command: Document) -> Stored<()> {
        let (name, collection) =
            command.iter().next().map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().to_owned())).unzip();
        let operation = match name.as_deref() {
            Some("update") => "bulkReplace",
            Some("delete") => "bulkDelete",
            Some("createIndexes") => "createIndex",
            _ => "command",
        };
        let collection = collection.unwrap_or_default();
        let reply = timed(&collection, operation, self.client.database(DATABASE).run_command(command)).await?;
        match reply.get("writeErrors") {
            Some(errors) => Err(MetadataError(format!("write errors: {errors}"), None)),
            None => Ok(()),
        }
    }

    /// An unordered, majority-acknowledged `update` or `delete` of a metadata collection;
    /// nothing is sent without statements.
    pub async fn write(&self, collection: &str, command: &str, list: &str, statements: Vec<Document>) -> Stored<()> {
        if statements.is_empty() {
            return Ok(());
        }
        let mut body = Document::new();
        body.insert(command, collection);
        body.insert(list, statements);
        body.extend(doc! {"ordered": false, "writeConcern": {"w": "majority"}});
        self.run(body).await
    }

    pub fn database(&self) -> mongodb::Database {
        self.client.database(DATABASE)
    }
}

/// The rows that match `filter`. Rows that do not parse are left out, so they are invisible.
/// They are read from their bytes, so that the user values in them stay as they are
/// (`bsonx::FromRaw`).
pub async fn rows<T: DeserializeOwned>(collection: &Collection<Document>, filter: Document) -> Stored<Vec<T>> {
    let raw = collection.clone_with_type::<RawDocumentBuf>();
    let find = async { raw.find(filter).await?.try_collect().await };
    let rows: Vec<RawDocumentBuf> =
        if METADATA.contains(&collection.name()) { timed(collection.name(), "list", find).await? } else { find.await? };
    Ok(parsed(&rows))
}

/// The rows that parse as `T`.
fn parsed<T: DeserializeOwned>(rows: &[RawDocumentBuf]) -> Vec<T> {
    rows.iter().filter_map(|row| bson::deserialize_from_slice(row.as_bytes()).ok()).collect()
}

/// The filter that selects the row with this `_id`.
pub fn by_id(key: &impl Serialize) -> Stored<Document> {
    Ok(doc! {"_id": bson::serialize_to_bson(key)?})
}

pub fn row(value: &impl Serialize) -> Stored<Document> {
    Ok(bson::serialize_to_document(value)?)
}

/// The heartbeat time before which a server counts as gone.
pub fn server_expiry() -> bson::DateTime {
    bson::DateTime::from_millis(bson::DateTime::now().timestamp_millis() - SERVER_EXPIRY_MILLIS)
}

pub fn is_duplicate_key(error: &mongodb::error::Error) -> bool {
    matches!(error.kind.as_ref(), ErrorKind::Write(WriteFailure::WriteError(write)) if write.code == 11000)
}

#[cfg(test)]
mod tests {
    use bson::oid::ObjectId;

    use super::*;
    use crate::model::IndexKey;

    /// A definition keeps a key that looks like Extended JSON, as a mapping char filter can have.
    #[test]
    fn a_catalog_row_is_read_as_it_is() {
        let mappings = doc! {"$date": "zz", "$numberLong": "5"};
        let definition = doc! {"analyzers": [{"name": "m", "charFilters": [{"type": "mapping", "mappings": mappings}]}]};
        let key = IndexKey { collection_uuid: bson::Uuid::new(), index_name: "default".to_owned() };
        let entry = CatalogEntry {
            key,
            index_id: ObjectId::new(),
            schema_version: 1,
            definition: definition.clone(),
            customer_definition: Some(definition),
        };
        let row = bson::serialize_to_raw_document_buf(&entry).unwrap();
        assert_eq!(parsed::<CatalogEntry>(&[row]), vec![entry]);
    }
}
