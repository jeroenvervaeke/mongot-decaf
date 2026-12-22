//! The metadata updater: this server's heartbeat, readiness and index stats on mongod, and the
//! removal of what dropped collections and dead servers left behind (`CommunityMetadataUpdater`,
//! `DroppedCollectionIndexCleaner`, `CommunityReadinessChecker`).

use std::collections::HashMap;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use bson::doc;
use bson::oid::ObjectId;

use super::{Indexes, Unreadable};
use crate::definition::IndexKind;
use crate::live::LiveIndex;
use crate::metrics::metadata::timed;
use crate::model::{Detail, GenerationStats, ServerState, StatsKey, StatsRow, Status, stats_type};
use crate::store::{Store, Stored, by_id, row, rows, server_expiry};

const LOGGER: &str = "com.xgen.mongot.config.provider.community.CommunityMetadataUpdater";
const CLEANER: &str = "com.xgen.mongot.config.provider.community.DroppedCollectionIndexCleaner";
const STALE_SERVER_SWEEP_PERIOD: Duration = Duration::from_secs(60 * 60);

type Rows = HashMap<StatsKey, StatsRow>;

/// Writes this server's state to mongod.
pub struct MetadataUpdater {
    pub server_id: ObjectId,
    pub store: Store,
    pub indexes: Arc<Indexes>,
    /// This server's row: its heartbeat comes first in every run.
    pub server_state: Arc<crate::server_state::ServerState>,
    /// Where `DroppedCollectionIndexCleaner` reads collection infos.
    pub metadata: crate::replication::SyncSource<crate::mongod::MetadataClients>,
    /// Signalled when the first run is over, whether it could reach mongod or not.
    pub first_run: tokio::sync::Notify,
}

impl MetadataUpdater {
    /// Runs every `period` until the task is aborted.
    pub async fn run(self: Arc<Self>, period: Duration) {
        let (mut written, mut swept) = (None, None);
        loop {
            // Without a usable catalog, or before the server's row exists, the run is skipped.
            if self.server_state.tick().await
                && let Err(error) = self.tick(&mut written, &mut swept).await
            {
                crate::warn!(LOGGER, "Periodic catalog work failed, will retry on next run.", "error" => error.to_string());
            }
            self.first_run.notify_one();
            tokio::time::sleep(period).await;
        }
    }

    async fn tick(&self, written: &mut Option<Rows>, swept: &mut Option<Instant>) -> Stored<()> {
        let written = match written {
            Some(written) => written,
            None => written.insert(self.start().await?),
        };
        let current = self.stats_rows();
        let (mut deletes, mut updates) = (Vec::new(), Vec::new());
        for key in written.keys().filter(|key| !current.contains_key(key)) {
            deletes.push(doc! {"q": by_id(key)?, "limit": 1});
        }
        let is_changed = |new: &&StatsRow| written.get(&new.key) != Some(new);
        for new in current.values().filter(is_changed) {
            updates.push(doc! {"q": by_id(&new.key)?, "u": row(new)?, "upsert": true});
        }
        self.store.write("indexStats", "delete", "deletes", deletes).await?;
        self.store.write("indexStats", "update", "updates", updates).await?;
        *written = current;
        self.remove_indexes_of_dropped_collections().await?;
        if swept.is_none_or(|at| at.elapsed() >= STALE_SERVER_SWEEP_PERIOD) {
            *swept = Some(Instant::now());
            let filter = doc! {"lastHeartbeatTs": {"$lt": server_expiry()}};
            for server in rows::<ServerState>(&self.store.servers, filter).await? {
                let of_server = doc! {"_id.serverId": server.id};
                timed("indexStats", "deleteMany", self.store.stats.delete_many(of_server)).await?;
                let server = doc! {"_id": server.id};
                timed("serverState", "delete", self.store.servers.delete_one(server)).await?;
            }
        }
        Ok(())
    }

    /// The stats rows this server wrote in an earlier life.
    async fn start(&self) -> Stored<Rows> {
        let filter = doc! {"_id.serverId": self.server_id};
        let written: Vec<StatsRow> = rows(&self.store.stats, filter).await?;
        Ok(written.into_iter().map(|row| (row.key, row)).collect())
    }

    /// What this server reports now: its live indexes, and FAILED for catalog definitions it
    /// cannot read.
    fn stats_rows(&self) -> Rows {
        let server_id = self.server_id;
        let mut rows = Rows::new();
        let row = |index_id, kind: IndexKind, main_index, staged_index| {
            let (key, kind) = (StatsKey { server_id, index_id }, stats_type(kind).to_owned());
            (key, StatsRow { key, kind, main_index, staged_index })
        };
        for (main, staged) in self.indexes.generations() {
            let staged = staged.as_deref().map(generation_stats);
            let kind = main.stored.identity.kind;
            rows.extend([row(main.entry.index_id, kind, Some(generation_stats(&main)), staged)]);
        }
        for Unreadable(entry, kind, error) in self.indexes.unreadable() {
            let Some(kind) = kind else { continue };
            let (key, empty) = row(entry.index_id, kind, None, None);
            let reported = rows.entry(key).or_insert(empty);
            let main = reported.main_index.as_ref().map(|main| main.status.status_code);
            let serving = main.is_some_and(Status::can_service_queries);
            let tail = if serving { ". You are still using your last valid index." } else { "" };
            let failed = Some(GenerationStats {
                status: Detail::new(Status::Failed, Some(format!("Invalid definition: {error}{tail}"))),
                definition: entry.definition,
                user_definition: entry.customer_definition,
                synonym_detailed_status_map: None,
            });
            match main {
                None => reported.main_index = failed,
                Some(Status::DoesNotExist) => {}
                Some(_) => reported.staged_index = failed,
            }
        }
        rows
    }

    /// Deletes the catalog rows of indexes whose collection is gone, once every active server
    /// reports that it has nothing left of the index.
    async fn remove_indexes_of_dropped_collections(&self) -> Stored<()> {
        let mut dropped = self.indexes.generations();
        dropped.retain(|(main, _)| main.status() == Status::DoesNotExist);
        if dropped.is_empty() {
            return Ok(());
        }
        let active = self.store.active_servers().await?;
        if active.is_empty() {
            crate::warn!(
                CLEANER,
                "No active servers found while checking for dropped collection indexes; skipping cleanup to avoid decisions based on stale server state"
            );
            return Ok(());
        }
        let is_gone = |g: &GenerationStats| g.status.status_code == Status::DoesNotExist;
        for (index, _) in dropped {
            let filter = doc! {"_id.indexId": index.entry.index_id};
            let stats: Vec<StatsRow> = rows(&self.store.stats, filter).await?;
            let gone_on = |server: &ServerState| {
                let row = stats.iter().find(|row| row.key.server_id == server.id);
                let generations = row.map(|row| [&row.main_index, &row.staged_index]);
                generations.is_some_and(|both| both.into_iter().flatten().all(is_gone))
            };
            if !active.iter().all(gone_on) {
                continue;
            }
            let identity = &index.stored.identity;
            let clients = self.metadata.now().ok_or_else(|| crate::store::MetadataError::unavailable("resolve collection infos"))?;
            let collections = crate::mongod::collections(&clients.collections, &identity.database).await?;
            let mut uuids = collections.iter().filter_map(|c| c.info.uuid.as_ref()?.to_uuid().ok());
            if !uuids.any(|uuid| uuid == identity.collection_uuid) {
                timed("indexCatalog", "delete", self.store.catalog.delete_one(by_id(&index.entry.key)?)).await?;
                crate::info!(CLEANER, "Deleted AIC entry for dropped collection", "indexId" => index.entry.index_id.to_hex(), "db" => identity.database);
            }
        }
        Ok(())
    }
}

fn generation_stats(index: &LiveIndex) -> GenerationStats {
    let is_search = index.stored.identity.kind == IndexKind::Search;
    GenerationStats {
        status: index.detail(),
        definition: index.entry.definition.clone(),
        user_definition: Some(index.stored.definition.to_external()),
        synonym_detailed_status_map: is_search.then(|| {
            let engine = index.engine.read().unwrap_or_else(PoisonError::into_inner);
            engine.synonyms.iter().map(|(name, synonyms)| (name.clone(), synonyms.status.clone())).collect()
        }),
    }
}
