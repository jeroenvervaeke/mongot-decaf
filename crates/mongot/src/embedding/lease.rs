//! The lease of a materialized view in `auto_embedding_leases`: who writes the view, how far it
//! has followed its source collection and whether it can be queried (`Lease`,
//! `StaticLeaderLeaseManager`). Java and Rust mongots share these documents.

use std::collections::BTreeMap;

use bson::{Bson, Document, Timestamp, doc};
use mongodb::Collection;
use mongodb::options::{CollectionOptions, ReadConcern, WriteConcern};
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use super::writer::InitialSync;
use crate::json::spaced;
use crate::metrics::embedding::stored;
use crate::model::Status;
use crate::replication::{Position, ScanPosition, token_time};
use crate::store::{DATABASE, MetadataError, Stored, row, rows};

const LEASES: &str = "embedding.leasing.stats.leaseTableCollection";

const FIRST_VERSION: i64 = 1;
const EXPIRATION_MILLIS: i64 = 300_000;
/// `IndexFormatVersion.CURRENT`. A Java mongot stops when a lease has another one.
const INDEX_FORMAT: i32 = 6;
/// The commit info of a view that nothing has been written to.
const NO_COMMIT: &str = "{}";

#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lease {
    /// The name of the view's collection.
    #[serde(rename = "_id")]
    id: String,
    schema_version: i64,
    collection_uuid: String,
    collection_name: String,
    lease_owner: String,
    lease_expiration: bson::DateTime,
    /// Counts the writes of the lease; a write only replaces the version it was made from.
    lease_version: i64,
    /// The checkpoint of the view's replication, see [`Lease::position`].
    commit_info: String,
    latest_index_definition_version: String,
    index_definition_version_status_map: BTreeMap<String, VersionStatus>,
    materialized_view_collection_metadata: Document,
    steady_as_of_oplog_position: Option<Timestamp>,
    cleanup_state: String,
    epoch: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VersionStatus {
    is_queryable: bool,
    index_status_code: Status,
}

/// The checkpoint in a lease (`IndexCommitUserData`), stored as extended JSON.
#[skip_serializing_none]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommitInfo {
    change_stream_resume_info: Option<StreamResume>,
    backend_index_version: i32,
    initial_sync_resume_info: Option<SyncResume>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamResume {
    namespace: String,
    resume_token: Document,
}

/// Views are only scanned in `_id` order, so the natural-order forms do not occur.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncResume {
    bufferless_initial_sync: ScanResume,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanResume {
    /// A BSON timestamp as one number.
    high_water_mark: i64,
    last_scanned_id: Bson,
}

impl Lease {
    /// The lease of a view that has not been written yet. `source` is the uuid and the name of
    /// the collection the view is made from, `metadata` describes the view's collection.
    pub fn new(id: &str, source: (bson::Uuid, &str), definition_version: &str, metadata: Document) -> Self {
        let not_started = VersionStatus { is_queryable: false, index_status_code: Status::NotStarted };
        Self {
            id: id.to_owned(),
            schema_version: 1,
            collection_uuid: source.0.to_string(),
            collection_name: source.1.to_owned(),
            lease_owner: "localhost".to_owned(),
            lease_expiration: bson::DateTime::now(),
            lease_version: FIRST_VERSION,
            commit_info: NO_COMMIT.to_owned(),
            latest_index_definition_version: definition_version.to_owned(),
            index_definition_version_status_map: BTreeMap::from([(definition_version.to_owned(), not_started)]),
            materialized_view_collection_metadata: metadata,
            steady_as_of_oplog_position: None,
            cleanup_state: "NOT_ELIGIBLE".to_owned(),
            epoch: Some(0),
        }
    }

    /// Whether the view has caught up with its source for this definition version.
    pub fn is_queryable(&self, definition_version: &str) -> bool {
        self.index_definition_version_status_map.get(definition_version).is_some_and(|status| status.is_queryable)
    }

    /// Where the replication of the view goes on.
    pub fn position(&self) -> Option<Position> {
        let json: serde_json::Value = serde_json::from_str(&self.commit_info).ok()?;
        let commit: CommitInfo = bson::deserialize_from_bson(Bson::try_from(json).ok()?).ok()?;
        if let Some(scan) = commit.initial_sync_resume_info {
            let ScanResume { high_water_mark, last_scanned_id } = scan.bufferless_initial_sync;
            return Some(Position::InitialSync(timestamp(high_water_mark), ScanPosition::Id(last_scanned_id)));
        }
        let StreamResume { namespace, resume_token } = commit.change_stream_resume_info?;
        Some(Position::Steady(namespace.split_once('.')?.1.to_owned(), resume_token))
    }

    /// The lease after the view was written up to `position` of a collection in `database`.
    pub fn checkpointed(&self, database: &str, position: Position) -> Self {
        Self { commit_info: commit_info(database, position), ..self.next() }
    }

    /// Forgets the checkpoint, for a scan from the start. The next write of the lease stores that.
    pub fn restart(&mut self) {
        self.commit_info = NO_COMMIT.to_owned();
    }

    /// The lease for a definition version that it may not know yet. Unless the view can stay as
    /// it is, the new version scans the collection again, from where the old one had got in the
    /// oplog. As in the reference, only the next write of the lease stores this.
    pub fn for_version(mut self, database: &str, definition_version: &str, initial_sync: InitialSync) -> Self {
        if self.index_definition_version_status_map.contains_key(definition_version) {
            return self;
        }
        let is_queryable = initial_sync == InitialSync::Skip && self.is_queryable(&self.latest_index_definition_version);
        let status = VersionStatus { is_queryable, index_status_code: Status::NotStarted };
        self.index_definition_version_status_map.insert(definition_version.to_owned(), status);
        self.latest_index_definition_version = definition_version.to_owned();
        if initial_sync == InitialSync::Run {
            let rescan = |reached| commit_info(database, Position::InitialSync(reached, ScanPosition::Id(Bson::MinKey)));
            self.commit_info = self.reached().map_or_else(|| NO_COMMIT.to_owned(), rescan);
            self.steady_as_of_oplog_position = None;
        }
        self
    }

    /// Whether the lease already has this status for a definition version.
    pub fn has_status(&self, definition_version: &str, status: Status) -> bool {
        self.index_definition_version_status_map.get(definition_version).is_some_and(|known| known.index_status_code == status)
    }

    /// The lease after the view reached `status` for a definition version. A view that was
    /// steady once stays queryable, from the oplog position of its checkpoint at that moment.
    pub fn with_status(&self, definition_version: &str, status: Status) -> Self {
        let mut lease = self.next();
        let is_queryable = status == Status::Steady || self.is_queryable(definition_version);
        let entry = VersionStatus { is_queryable, index_status_code: status };
        lease.index_definition_version_status_map.insert(definition_version.to_owned(), entry);
        if status == Status::Steady && lease.steady_as_of_oplog_position.is_none() {
            lease.steady_as_of_oplog_position = self.reached();
        }
        lease
    }

    /// The oplog time of the change stream's checkpoint.
    fn reached(&self) -> Option<Timestamp> {
        match self.position()? {
            Position::Steady(_, token) => token_time(&token),
            _ => None,
        }
    }

    fn next(&self) -> Self {
        let lease_expiration = bson::DateTime::from_millis(bson::DateTime::now().timestamp_millis() + EXPIRATION_MILLIS);
        Self { lease_version: self.lease_version + 1, lease_expiration, cleanup_state: "NOT_ELIGIBLE".to_owned(), ..self.clone() }
    }
}

fn commit_info(database: &str, position: Position) -> String {
    let mut commit = CommitInfo { change_stream_resume_info: None, backend_index_version: INDEX_FORMAT, initial_sync_resume_info: None };
    match position {
        Position::Steady(collection, resume_token) => {
            commit.change_stream_resume_info = Some(StreamResume { namespace: format!("{database}.{collection}"), resume_token });
        }
        Position::InitialSync(reached, ScanPosition::Id(last_scanned_id)) => {
            let high_water_mark = (u64::from(reached.time) << 32 | u64::from(reached.increment)).cast_signed();
            let bufferless_initial_sync = ScanResume { high_water_mark, last_scanned_id };
            commit.initial_sync_resume_info = Some(SyncResume { bufferless_initial_sync });
        }
        _ => return NO_COMMIT.to_owned(),
    }
    bson::serialize_to_bson(&commit).map_or_else(|_| NO_COMMIT.to_owned(), |commit| spaced(&commit.into_canonical_extjson()))
}

fn timestamp(value: i64) -> Timestamp {
    let [a, b, c, d, e, f, g, h] = value.to_be_bytes();
    Timestamp { time: u32::from_be_bytes([a, b, c, d]), increment: u32::from_be_bytes([e, f, g, h]) }
}

/// The lease collection, read and written with read concern `linearizable` on the primary.
pub struct Leases(Collection<Document>);

impl Leases {
    pub fn new(client: &mongodb::Client) -> Self {
        let options = CollectionOptions::builder().read_concern(ReadConcern::linearizable()).write_concern(WriteConcern::majority());
        Self(client.database(DATABASE).collection_with_options("auto_embedding_leases", options.build()))
    }

    pub async fn read(&self, id: &str) -> Stored<Option<Lease>> {
        Ok(stored(LEASES, "getLease", rows(&self.0, doc! {"_id": id})).await?.pop())
    }

    pub async fn delete(&self, id: &str) -> Stored<()> {
        self.0.delete_one(doc! {"_id": id}).await?;
        Ok(())
    }

    /// Writes `updated` over `current`. The first write of a lease creates it; a later one is
    /// refused when another writer changed the lease since `current` was read.
    pub async fn write(&self, current: &Lease, updated: &Lease) -> Stored<()> {
        let id = doc! {"_id": &current.id};
        if current.lease_version == FIRST_VERSION {
            stored(LEASES, "createLease", self.0.replace_one(id, row(updated)?).upsert(true).into_future()).await?;
            return Ok(());
        }
        let written = doc! {"$and": [{"leaseVersion": updated.lease_version}, {"commitInfo": &updated.commit_info}]};
        let unchanged = doc! {"$or": [{"leaseVersion": current.lease_version}, written]};
        let replace = self.0.replace_one(doc! {"$and": [id, unchanged]}, row(updated)?).into_future();
        let replaced = stored(LEASES, "updateLease", replace).await?;
        if replaced.matched_count == 0 {
            let problem = format!("Fails to update lease for {} please check Lease collection to clean up corrupted records", current.id);
            return Err(MetadataError::from(mongodb::error::Error::custom(problem)));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "826B2472BD000000022B0429296E1404";
    const REACHED: Timestamp = Timestamp { time: 0x6B24_72BD, increment: 2 };

    fn new() -> Lease {
        Lease::new("mv", (bson::Uuid::from_bytes([9; 16]), "products"), "0", doc! {"collectionName": "mv"})
    }

    fn stream() -> Position {
        Position::Steady("products".to_owned(), doc! {"_data": TOKEN})
    }

    #[test]
    fn a_checkpoint_and_a_status_each_count_the_version_on() {
        assert!(!new().is_queryable("0") && new().position().is_none());
        let steady = new().checkpointed("test", stream()).with_status("0", Status::Steady);
        assert_eq!(steady.lease_version, 3);
        assert_eq!(steady.position(), Some(stream()));
        assert_eq!(steady.steady_as_of_oplog_position, Some(REACHED));
        let resync = steady.with_status("0", Status::InitialSync);
        assert!(resync.is_queryable("0") && resync.has_status("0", Status::InitialSync));
    }

    #[test]
    fn a_new_definition_scans_again_from_the_checkpoint_unless_the_view_stays() {
        let steady = new().checkpointed("test", stream()).with_status("0", Status::Steady);
        let kept = steady.clone().for_version("test", "1", InitialSync::Skip);
        assert!(kept.is_queryable("1") && kept.position() == Some(stream()));
        let rescanned = steady.clone().for_version("test", "1", InitialSync::Run);
        assert!(!rescanned.is_queryable("1") && rescanned.steady_as_of_oplog_position.is_none());
        assert_eq!(rescanned.position(), Some(Position::InitialSync(REACHED, ScanPosition::Id(Bson::MinKey))));
        assert_eq!(rescanned.latest_index_definition_version, "1");
        assert_eq!(steady.clone().for_version("test", "0", InitialSync::Run), steady);
    }

    #[test]
    fn the_lease_document_has_the_reference_form() {
        let lease = new().checkpointed("test", stream());
        let written = bson::serialize_to_document(&lease).unwrap();
        assert_eq!(written.get_i64("schemaVersion").unwrap(), 1);
        assert_eq!(written.get_str("collectionUuid").unwrap(), "09090909-0909-0909-0909-090909090909");
        assert_eq!(written.get_str("cleanupState").unwrap(), "NOT_ELIGIBLE");
        assert_eq!(written.get_i64("epoch").unwrap(), 0);
        assert!(!written.contains_key("steadyAsOfOplogPosition"));
        let commit = r#"{"changeStreamResumeInfo": {"namespace": "test.products", "resumeToken": {"_data": "826B2472BD000000022B0429296E1404"}}, "backendIndexVersion": {"$numberInt": "6"}}"#;
        assert_eq!(written.get_str("commitInfo").unwrap(), commit);
        assert_eq!(bson::deserialize_from_document::<Lease>(written).unwrap(), lease);
    }

    #[test]
    fn a_scan_checkpoint_has_the_reference_form() {
        let scan = Position::InitialSync(REACHED, ScanPosition::Id(Bson::Int32(7)));
        let lease = new().checkpointed("test", scan.clone());
        let commit = r#"{"backendIndexVersion": {"$numberInt": "6"}, "initialSyncResumeInfo": {"bufferlessInitialSync": {"highWaterMark": {"$numberLong": "7720421817294258178"}, "lastScannedId": {"$numberInt": "7"}}}}"#;
        assert_eq!(lease.commit_info, commit);
        assert_eq!(lease.position(), Some(scan));
    }
}
