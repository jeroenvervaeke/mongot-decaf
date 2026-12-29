//! This server's row in `serverState` on mongod: the heartbeat of the metadata updater and the
//! readiness that `/ready` reports.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bson::oid::ObjectId;
use bson::{Document, doc};

use crate::indexes::Indexes;
use crate::metrics::metadata::timed;
use crate::model::Status;
use crate::store::{Store, Stored};
use crate::topology::{Topology, TopologyError};

const UPDATER: &str = "com.xgen.mongot.config.provider.community.CommunityMetadataUpdater";
const CHECKER: &str = "com.xgen.mongot.config.provider.community.CommunityReadinessChecker";
/// `ServerStateEntry.READINESS_STATE_EXPIRE_TIME`: a stored `ready` older than this is not kept.
const READINESS_EXPIRY_MILLIS: i64 = 15 * 60 * 1000;

/// What a `/ready` request tolerates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Allow {
    #[serde(deserialize_with = "boolean")]
    pub allow_failed_indexes: bool,
    #[serde(deserialize_with = "boolean")]
    pub allow_quarantined_indexes: bool,
}

/// `true` or `false` in any case.
fn boolean<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let text: String = serde::Deserialize::deserialize(deserializer)?;
    text.to_ascii_lowercase().parse().map_err(serde::de::Error::custom)
}

pub struct ServerState {
    pub store: Store,
    pub id: ObjectId,
    pub name: Option<String>,
    pub topology: Arc<Topology>,
    /// Journal entries that did not parse. They hold readiness.
    pub quarantined: Vec<crate::journal::Quarantined>,
    pub started: AtomicBool,
    pub ready: AtomicBool,
}

impl ServerState {
    /// The server's part of a metadata updater run: the first run creates the `indexStats`
    /// indexes and this server's row, later runs write the heartbeat. `false` means the rest of
    /// the run must be skipped, because the catalog cannot be used.
    pub async fn tick(&self) -> bool {
        match self.topology.require_match().await {
            Ok(()) => {}
            Err(e @ (TopologyError::Sharded | TopologyError::NotSharded)) => {
                crate::error!(UPDATER, "Skipping metadata updater tick due to cluster topology mismatch.", "stack_trace" => e.to_string());
                return false;
            }
            Err(e @ TopologyError::Unavailable) => {
                crate::warn!(UPDATER, "Skipping metadata updater tick; unable to determine cluster topology.", "stack_trace" => e.to_string());
                return false;
            }
        }
        if !self.started.load(Ordering::Relaxed) {
            if let Err(e) = self.start().await {
                crate::info!(UPDATER, "Waiting for database to startup to initialize indexes...", "stack_trace" => crate::log::chain(&e));
                return false;
            }
            crate::info!(UPDATER, "Indexes built and cache initialized, starting update thread");
            self.started.store(true, Ordering::Relaxed);
        }
        let heartbeat = doc! {"$set": {"lastHeartbeatTs": bson::DateTime::now()}};
        match timed("serverState", "updateOne", self.store.servers.update_one(self.key(), heartbeat)).await {
            Ok(result) if result.matched_count == 1 => {}
            Ok(_) => {
                let name = self.name.as_deref().unwrap_or("<not-set>");
                crate::warn!(
                    UPDATER,
                    &format!("Failed to update server state entry for server: CommunityServerInfo{{id={}, name={name}}}", self.id)
                );
            }
            Err(e) => {
                crate::warn!(UPDATER, "error updating server status", "stack_trace" => crate::log::chain(&e));
            }
        }
        true
    }

    /// Marks the server as shut down, once and without retrying.
    pub async fn mark_shutdown(&self) {
        let shutdown = doc! {"$set": {"shutdown": true}};
        if let Err(e) = timed("serverState", "updateOne", self.store.servers.update_one(self.key(), shutdown)).await {
            crate::warn!(UPDATER, "Failed to mark server as shutdown", "stack_trace" => crate::log::chain(&e));
        }
    }

    /// `CommunityReadinessChecker.isReady`. Once ready, a server stays ready until it exits.
    pub async fn is_ready(&self, indexes: &Indexes, allow: Allow) -> Stored<bool> {
        if self.ready.load(Ordering::Relaxed) {
            return Ok(true);
        }
        let live = indexes.generations();
        let servable = |status| match status {
            Status::Steady | Status::RecoveringTransient | Status::RecoveringNonTransient | Status::DoesNotExist | Status::Stale => true,
            Status::Failed => allow.allow_failed_indexes,
            Status::Unknown | Status::NotStarted | Status::InitialSync => false,
        };
        let not_ready = if !indexes.replication_initialized() {
            Some("Not ready, waiting on replication to be initialized...")
        } else if !self.quarantined.is_empty() && !allow.allow_quarantined_indexes {
            Some("Not ready, quarantined live index(es) present.")
        } else if self.topology.require_match().await.is_err() {
            Some("Not ready, unable to determine cluster topology")
        } else {
            let row = timed("serverState", "list", self.store.servers.find_one(self.key())).await?.unwrap_or_default();
            if row.get_bool("shutdown").unwrap_or(true) || readiness_expired(&row) {
                Some("Not ready, server state entry missing, shutdown, or readiness expired...")
            } else if row.get_bool("ready").unwrap_or(false) {
                crate::info!(CHECKER, "Server was already marked as ready");
                None
            } else if !self
                .store
                .readable_catalog()
                .await?
                .iter()
                .all(|entry| live.iter().any(|(main, _)| main.entry.index_id == entry.index_id))
            {
                Some("Not ready, mongot is missing indexes from catalog")
            } else if !live.iter().all(|(main, _)| servable(main.status())) {
                Some("Not ready, indexes not ready to serve queries...")
            } else {
                crate::info!(CHECKER, "Server is ready!");
                let ready = doc! {"$set": {"ready": true}};
                timed("serverState", "updateOne", self.store.servers.update_one(self.key(), ready)).await?;
                None
            }
        };
        not_ready.inspect(|why| crate::info!(CHECKER, why));
        self.ready.store(not_ready.is_none(), Ordering::Relaxed);
        Ok(not_ready.is_none())
    }

    fn key(&self) -> Document {
        doc! {"_id": self.id}
    }

    /// Creates the `indexStats` indexes and writes this server's row. A row of an earlier run
    /// keeps its `ready` when its heartbeat is recent, so a restart does not wait for indexes.
    async fn start(&self) -> Result<(), mongodb::error::Error> {
        for field in ["_id.serverId", "_id.indexId"] {
            let index = doc! {"key": {field: 1}, "name": format!("{field}_1"), "background": true};
            let create = doc! {"createIndexes": "indexStats", "indexes": [index], "writeConcern": {"w": "majority"}};
            self.store.database().run_command(create).await?;
        }
        let previous = timed("serverState", "list", self.store.servers.find_one(self.key())).await?;
        let ready = previous.is_some_and(|row| row.get_bool("ready").unwrap_or(false) && !readiness_expired(&row));
        let hex = self.id.to_hex();
        let row = doc! {
            "_id": self.id,
            "serverName": self.name.as_ref().map_or(hex.clone(), |name| format!("{name}.{hex}")),
            "lastHeartbeatTs": bson::DateTime::now(),
            "ready": ready,
            "shutdown": false,
        };
        timed("serverState", "replace", self.store.servers.replace_one(self.key(), row).upsert(true)).await?;
        Ok(())
    }
}

fn readiness_expired(row: &Document) -> bool {
    let now = bson::DateTime::now().timestamp_millis();
    row.get_datetime("lastHeartbeatTs").is_ok_and(|heartbeat| heartbeat.timestamp_millis() < now - READINESS_EXPIRY_MILLIS)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(0, false)]
    #[case(READINESS_EXPIRY_MILLIS + 1000, true)]
    fn readiness_expires_with_the_heartbeat(#[case] age_millis: i64, #[case] expired: bool) {
        let heartbeat = bson::DateTime::from_millis(bson::DateTime::now().timestamp_millis() - age_millis);
        assert_eq!(readiness_expired(&doc! {"lastHeartbeatTs": heartbeat}), expired);
    }
}
