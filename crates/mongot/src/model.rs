//! Values every part shares: index kind and status, and the rows of the metadata collections.

use std::collections::BTreeMap;

use bson::Document;
use bson::oid::ObjectId;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::definition::IndexKind;

/// The name of an index kind in the `type` of a row of `indexStats`.
pub fn stats_type(kind: IndexKind) -> &'static str {
    match kind {
        IndexKind::Search => "SEARCH",
        IndexKind::VectorSearch => "VECTOR_SEARCH",
    }
}

/// The internal status of one index generation (`IndexStatus.StatusCode`), named as in `indexStats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Status {
    DoesNotExist,
    NotStarted,
    InitialSync,
    Stale,
    RecoveringTransient,
    RecoveringNonTransient,
    Steady,
    Failed,
    /// Also what a status name written by a newer mongot reads as.
    #[serde(other)]
    Unknown,
}

impl Status {
    pub fn can_service_queries(self) -> bool {
        use Status::{RecoveringNonTransient, RecoveringTransient, Stale, Steady};
        matches!(self, Steady | Stale | RecoveringTransient | RecoveringNonTransient)
    }
}

/// The status of one synonym mapping (`SynonymStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SynonymStatus {
    Failed,
    Invalid,
    SyncEnqueued,
    InitialSync,
    ReadyUpdating,
    Ready,
}

/// The `_id` of a row of `indexCatalog`. A row whose `_id` has other fields does not parse.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IndexKey {
    pub collection_uuid: bson::Uuid,
    pub index_name: String,
}

/// One row of `__mdb_internal_search.indexCatalog` (`IndexEntry`).
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogEntry {
    #[serde(rename = "_id")]
    pub key: IndexKey,
    pub index_id: ObjectId,
    pub schema_version: i32,
    /// The internal definition, as `SearchIndexDefinition.toBson` writes it.
    #[serde(deserialize_with = "crate::bsonx::exact")]
    pub definition: Document,
    /// The definition as the user sent it.
    #[serde(default, deserialize_with = "crate::bsonx::exact_option")]
    pub customer_definition: Option<Document>,
}

impl CatalogEntry {
    pub fn database(&self) -> &str {
        self.definition.get_str("database").unwrap_or_default()
    }
}

/// The `_id` of a row of `indexStats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsKey {
    pub server_id: ObjectId,
    pub index_id: ObjectId,
}

/// One row of `indexStats`: what one server reports about one index (`IndexStatsEntry`).
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsRow {
    #[serde(rename = "_id")]
    pub key: StatsKey,
    /// `SEARCH` or `VECTOR_SEARCH`.
    #[serde(rename = "type")]
    pub kind: String,
    pub main_index: Option<GenerationStats>,
    pub staged_index: Option<GenerationStats>,
}

/// Which build of an index a generation is (`index/version/Generation.java`). Java gives every new
/// build of an index the next user version, and a rebuild after a failure the same user version
/// with the next attempt number.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Generation {
    pub user_version: u32,
    pub attempt: u32,
}

/// One generation in a stats row (`DetailedIndexStats`).
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationStats {
    pub status: Detail<Status>,
    #[serde(deserialize_with = "crate::bsonx::exact")]
    pub definition: Document,
    #[serde(default, deserialize_with = "crate::bsonx::exact_option")]
    pub user_definition: Option<Document>,
    /// By synonym mapping name. Search generations always have it, vector ones never.
    pub synonym_detailed_status_map: Option<BTreeMap<String, Detail<SynonymStatus>>>,
}

/// A status with the message that explains it.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Detail<S> {
    pub status_code: S,
    pub message: Option<String>,
    /// The time a stale or recovering index has the data of.
    pub optime: Option<bson::Timestamp>,
}

impl<S> Detail<S> {
    pub fn new(status_code: S, message: Option<String>) -> Self {
        Self { status_code, message, optime: None }
    }
}

/// One row of `serverState` (`ServerStateEntry`). An absent or null flag is false.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerState {
    #[serde(rename = "_id")]
    pub id: ObjectId,
    pub server_name: String,
    pub last_heartbeat_ts: bson::DateTime,
    pub ready: Option<bool>,
    pub shutdown: Option<bool>,
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    #[test]
    fn a_status_name_of_a_newer_mongot_reads_as_unknown() {
        let row = doc! {"statusCode": "SOMETHING_NEWER", "message": "m"};
        let detail: Detail<Status> = bson::deserialize_from_document(row).unwrap();
        assert_eq!(detail.status_code, Status::Unknown);
    }

    #[test]
    fn a_catalog_key_with_an_extra_field_does_not_parse() {
        let key = doc! {"collectionUuid": bson::Uuid::new(), "indexName": "a", "shard": 1};
        assert!(bson::deserialize_from_document::<IndexKey>(key).is_err());
    }

    #[test]
    fn a_stats_row_is_written_with_the_reference_field_names() {
        let (server_id, index_id) = (ObjectId::new(), ObjectId::new());
        let status = Detail::new(Status::RecoveringNonTransient, None);
        let row = StatsRow {
            key: StatsKey { server_id, index_id },
            kind: stats_type(IndexKind::VectorSearch).to_owned(),
            main_index: Some(GenerationStats {
                status,
                definition: doc! {"name": "v"},
                user_definition: None,
                synonym_detailed_status_map: None,
            }),
            staged_index: None,
        };
        assert_eq!(
            bson::serialize_to_document(&row).unwrap(),
            doc! {
                "_id": {"serverId": server_id, "indexId": index_id},
                "type": "VECTOR_SEARCH",
                "mainIndex": {"status": {"statusCode": "RECOVERING_NON_TRANSIENT"}, "definition": {"name": "v"}},
            }
        );
    }
}
