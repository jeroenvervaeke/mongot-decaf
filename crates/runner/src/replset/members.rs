use std::time::Duration;

use bson::{Bson, Document, doc};
use mongodb::options::{Acknowledgment, CollectionOptions, WriteConcern};

use super::lifecycle::direct_client;
use super::{CommandError, MONGOD_PORT, ReplicaSet};
use crate::docker::{self, DockerError};

/// How long `replSetStepDown` keeps the old primary from standing again.
const STEP_DOWN_SECS: i32 = 10;
/// How long a stopped member gets to shut down cleanly.
const STOP_TIMEOUT_SECS: &str = "60";
/// The size of one filler document for oplog truncation.
const FILLER_BYTES: usize = 4 * 1024 * 1024;
/// CappedPositionLost.
const CAPPED_POSITION_LOST: i32 = 136;
/// A batched insert is one oplog entry of at most 32 MB (BSONObjectTooLarge, 10334 above it).
/// The batch goes out with `insert_many`, as an OP_MSG document sequence: mongod 8.0 rejects an
/// `insert` command document over 16 MB.
const FILLER_BATCH: i64 = 5;
/// Where filler documents go; dropped afterwards and by every reset.
const FILLER_DB: &str = "conformance_filler";
const ELECTION_TIMEOUT: Duration = Duration::from_secs(60);
/// How long one filler batch waits for every running member to write it.
const FILLER_WTIMEOUT: Duration = Duration::from_secs(60);
/// How long rolling the oplog over may take before the scenario fails.
const OPLOG_ROLL_TIMEOUT: Duration = Duration::from_secs(600);

/// A member step that failed.
#[derive(Debug, thiserror::Error)]
pub enum MemberError {
    #[error(transparent)]
    Docker(#[from] DockerError),
    #[error(transparent)]
    Command(#[from] CommandError),
    #[error("cannot connect to {member}: {source}")]
    Connect {
        member: String,
        source: mongodb::error::Error,
    },
    #[error("no secondary is running")]
    NoSecondary,
    #[error("the oplog did not roll over within {0:?}")]
    OplogRollTimeout(Duration),
    #[error("{0} running members do not fit a write concern")]
    TooManyMembers(usize),
    #[error("cannot write oplog filler: {0}")]
    Filler(mongodb::error::Error),
}

/// Which members a member step addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Primary,
    Secondary,
    All,
}

impl ReplicaSet {
    /// Steps the primary down and waits for a new one. `options` are extra fields of
    /// `replSetStepDown`.
    pub async fn step_down(&self, options: Document) -> Result<(), MemberError> {
        let old = self.primary().await?.container.clone();
        let mut command = doc! { "replSetStepDown": STEP_DOWN_SECS };
        command.extend(options);
        match self.admin_command(command).await {
            Ok(_) => {}
            // mongod closes the connections of a stepping-down primary; that is success.
            Err(CommandError::Driver(e)) if matches!(*e.kind, mongodb::error::ErrorKind::Io(_)) => {
            }
            Err(e) => return Err(e.into()),
        }
        let deadline = tokio::time::Instant::now() + ELECTION_TIMEOUT;
        loop {
            if let Ok(member) = self.primary().await
                && member.container != old
            {
                return Ok(());
            }
            if tokio::time::Instant::now() > deadline {
                return Err(CommandError::NoPrimary(ELECTION_TIMEOUT).into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Stops members with SIGTERM. Returns the indexes of the members stopped.
    pub async fn stop_members(&mut self, target: Target) -> Result<Vec<usize>, MemberError> {
        let indexes = self.resolve(target).await?;
        for &i in &indexes {
            if let Some(member) = self.members.get_mut(i) {
                docker::run(&["stop", "-t", STOP_TIMEOUT_SECS, &member.container]).await?;
                member.running = false;
            }
        }
        Ok(indexes)
    }

    /// Starts stopped members. Returns the indexes started, whose host ports may have changed.
    pub async fn start_members(&mut self, target: Target) -> Result<Vec<usize>, MemberError> {
        let indexes: Vec<usize> = match target {
            Target::All => (0..self.members.len())
                .filter(|i| self.members.get(*i).is_some_and(|m| !m.running))
                .collect(),
            Target::Primary | Target::Secondary => self.resolve(target).await?,
        };
        for &i in &indexes {
            let Some(member) = self.members.get_mut(i) else {
                continue;
            };
            docker::run(&["start", &member.container]).await?;
            member.host_port = docker::host_port(&member.container, MONGOD_PORT).await?;
            member.client =
                direct_client(member.host_port)
                    .await
                    .map_err(|source| MemberError::Connect {
                        member: member.container.clone(),
                        source,
                    })?;
            member.running = true;
        }
        self.wait_for_primary(ELECTION_TIMEOUT).await?;
        Ok(indexes)
    }

    /// Writes filler until every member's oldest oplog entry is newer than the newest one now,
    /// so resume tokens from before fail with `ChangeStreamHistoryLost`.
    pub async fn truncate_oplog(&self) -> Result<(), MemberError> {
        let newest = self.newest_oplog_ts().await?;
        let filler = "x".repeat(FILLER_BYTES);
        let running = self.members.iter().filter(|m| m.running).count();
        let w = u32::try_from(running).map_err(|_overflow| MemberError::TooManyMembers(running))?;
        let options = CollectionOptions::builder()
            .write_concern(
                WriteConcern::builder()
                    .w(Acknowledgment::Nodes(w))
                    .w_timeout(FILLER_WTIMEOUT)
                    .build(),
            )
            .build();
        let collection = self
            .primary_client()
            .await?
            .database(FILLER_DB)
            .collection_with_options::<Document>("filler", options);
        let deadline = tokio::time::Instant::now() + OPLOG_ROLL_TIMEOUT;
        let mut n: i64 = 0;
        while !self.oplog_starts_after(&newest).await? {
            if tokio::time::Instant::now() > deadline {
                return Err(MemberError::OplogRollTimeout(OPLOG_ROLL_TIMEOUT));
            }
            // Each batch waits for every running member: with w: 1 a slow secondary falls off
            // the end of the rolling oplog, goes stale and never rolls its own.
            let documents: Vec<Document> = (0..FILLER_BATCH)
                .map(|_| {
                    n += 1;
                    doc! { "_id": n, "pad": &filler }
                })
                .collect();
            collection
                .insert_many(documents)
                .await
                .map_err(MemberError::Filler)?;
        }
        self.command(
            FILLER_DB,
            doc! { "dropDatabase": 1, "writeConcern": { "w": "majority" } },
        )
        .await?;
        Ok(())
    }

    /// The members a target names: the primary, the first running secondary, or every member.
    async fn resolve(&self, target: Target) -> Result<Vec<usize>, MemberError> {
        let primary = self.primary().await?.container.clone();
        let index_of = |container: &str| self.members.iter().position(|m| m.container == container);
        Ok(match target {
            Target::All => (0..self.members.len()).collect(),
            Target::Primary => index_of(&primary).into_iter().collect(),
            Target::Secondary => vec![
                self.members
                    .iter()
                    .position(|m| m.running && m.container != primary)
                    .ok_or(MemberError::NoSecondary)?,
            ],
        })
    }

    async fn newest_oplog_ts(&self) -> Result<Bson, CommandError> {
        let reply = self
            .command("local", doc! { "find": "oplog.rs", "sort": { "$natural": -1 }, "limit": 1, "projection": { "ts": 1 } })
            .await?;
        first_ts(&reply).ok_or(CommandError::NoMember("with an oplog"))
    }

    async fn oplog_starts_after(&self, ts: &Bson) -> Result<bool, CommandError> {
        let Bson::Timestamp(limit) = ts else {
            return Ok(false);
        };
        let command = doc! { "find": "oplog.rs", "sort": { "$natural": 1 }, "limit": 1, "projection": { "ts": 1 } };
        let replies = match self.command_on_all("local", &command).await {
            // The oldest entry was deleted while the find read it: the oplog is still rolling.
            Err(CommandError::Driver(e))
                if matches!(
                    *e.kind,
                    mongodb::error::ErrorKind::Command(ref c) if c.code == CAPPED_POSITION_LOST
                ) =>
            {
                return Ok(false);
            }
            other => other?,
        };
        for reply in replies {
            match first_ts(&reply) {
                Some(Bson::Timestamp(oldest))
                    if (oldest.time, oldest.increment) > (limit.time, limit.increment) => {}
                _ => return Ok(false),
            }
        }
        Ok(true)
    }
}

fn first_ts(reply: &Document) -> Option<Bson> {
    reply
        .get_document("cursor")
        .ok()?
        .get_array("firstBatch")
        .ok()?
        .first()?
        .as_document()?
        .get("ts")
        .cloned()
}
