//! Filesystem snapshots in docker volumes: the data directories of the three members, and for an
//! index fixture mongot's data directory too. A restore copies them back, so mongot finds the
//! oplog its stored resume token points into.

use std::time::Duration;

use runner::docker::{self, DockerError};
use runner::mongot::{DATA_DIR, Mongot};
use runner::replset::{MemberError, Target};

use super::BenchEnv;

/// The label that marks snapshot volumes; they outlive a run, unlike the runner's volumes.
pub const SNAPSHOT_LABEL: &str = "mongot-bench.snapshot";
/// Copies of large data directories take long.
const COPY_TIMEOUT: Duration = Duration::from_secs(6 * 3600);
const MEMBER_DATA: &str = "/data/db";

/// A snapshot: the volumes named after its key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub key: String,
    /// A SHA-256 over the paths and contents of every file.
    pub checksum: String,
    pub with_mongot: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error(transparent)]
    Docker(#[from] DockerError),
    #[error("cannot stop or start the members: {0}")]
    Members(#[from] MemberError),
    #[error("snapshot {0} does not exist")]
    Missing(String),
    #[error("copy failed: {0}")]
    Copy(String),
}

impl BenchEnv {
    /// Snapshots the members, and `mongot`'s data volume when given. mongot must be stopped.
    /// The members are stopped for the copy and started again.
    pub async fn take_snapshot(
        &mut self,
        key: &str,
        mongot: Option<&Mongot>,
    ) -> Result<Snapshot, SnapshotError> {
        self.replset_mut().stop_members(Target::All).await?;
        let mut sums = Vec::new();
        let containers: Vec<String> = self
            .replset()
            .members()
            .iter()
            .map(|m| m.container.clone())
            .collect();
        for (i, container) in containers.iter().enumerate() {
            let volume = member_volume(key, i);
            create_volume(key, &volume).await?;
            let mount = format!("{volume}:/snap");
            sums.push(
                self.copy(
                    &["--volumes-from", container, "-v", &mount],
                    MEMBER_DATA,
                    "/snap",
                )
                .await?,
            );
        }
        if let Some(mongot) = mongot {
            let volume = mongot_volume(key);
            create_volume(key, &volume).await?;
            let data = format!("{}:{DATA_DIR}", mongot.data_volume());
            let mount = format!("{volume}:/snap");
            sums.push(
                self.copy(&["-v", &data, "-v", &mount], DATA_DIR, "/snap")
                    .await?,
            );
        }
        self.replset_mut().start_members(Target::All).await?;
        Ok(Snapshot {
            key: key.to_owned(),
            checksum: sha256_hex(sums.join("\n").as_bytes()),
            with_mongot: mongot.is_some(),
        })
    }

    /// Restores a snapshot into the members, and into `mongot`'s data volume when the snapshot
    /// has one; without one, mongot's data volume is emptied. mongot must be stopped.
    pub async fn restore_snapshot(
        &mut self,
        snapshot: &Snapshot,
        mongot: &Mongot,
    ) -> Result<(), SnapshotError> {
        if !volume_exists(&member_volume(&snapshot.key, 0)).await? {
            return Err(SnapshotError::Missing(snapshot.key.clone()));
        }
        self.replset_mut().stop_members(Target::All).await?;
        let containers: Vec<String> = self
            .replset()
            .members()
            .iter()
            .map(|m| m.container.clone())
            .collect();
        for (i, container) in containers.iter().enumerate() {
            let mount = format!("{}:/snap:ro", member_volume(&snapshot.key, i));
            self.copy(
                &["--volumes-from", container, "-v", &mount],
                "/snap",
                MEMBER_DATA,
            )
            .await?;
        }
        let data = format!("{}:{DATA_DIR}", mongot.data_volume());
        if snapshot.with_mongot {
            let mount = format!("{}:/snap:ro", mongot_volume(&snapshot.key));
            self.copy(&["-v", &data, "-v", &mount], "/snap", DATA_DIR)
                .await?;
        } else {
            self.run_helper(
                &["-v", &data],
                &format!("find {DATA_DIR} -mindepth 1 -delete"),
            )
            .await?;
        }
        self.replset_mut().start_members(Target::All).await?;
        Ok(())
    }

    /// Replaces `to` with a copy of `from` in a helper container and returns the checksum of
    /// the copy.
    async fn copy(&self, mounts: &[&str], from: &str, to: &str) -> Result<String, SnapshotError> {
        let script = format!(
            "find {to} -mindepth 1 -delete && cp -a {from}/. {to}/ && cd {to} && \
             find . -type f -print0 | sort -z | xargs -0 -r sha256sum | sha256sum | cut -d' ' -f1"
        );
        self.run_helper(mounts, &script).await
    }

    async fn run_helper(&self, mounts: &[&str], script: &str) -> Result<String, SnapshotError> {
        let label = docker::owner_label();
        // The mongod image runs as `mongodb`, but a new volume is owned by root; as root the
        // helper can write it, and `cp -a` keeps the files' owners.
        let mut args = vec![
            "run", "--rm", "--label", &label, "--memory", "256m", "--user", "0:0",
        ];
        args.extend(mounts);
        args.extend(["--entrypoint", "sh", self.helper_image(), "-c", script]);
        let output = docker::run_unchecked(&args, None, COPY_TIMEOUT).await?;
        match output.status {
            Some(0) => Ok(output.stdout.trim().to_owned()),
            _other => Err(SnapshotError::Copy(output.stderr)),
        }
    }
}

/// Whether a snapshot's volumes exist.
pub async fn exists(key: &str) -> Result<bool, DockerError> {
    volume_exists(&member_volume(key, 0)).await
}

fn member_volume(key: &str, index: usize) -> String {
    format!("{key}-m{}", index + 1)
}

fn mongot_volume(key: &str) -> String {
    format!("{key}-mongot")
}

async fn create_volume(key: &str, volume: &str) -> Result<(), DockerError> {
    let label = format!("{SNAPSHOT_LABEL}={key}");
    docker::run(&["volume", "create", "--label", &label, volume]).await?;
    Ok(())
}

async fn volume_exists(volume: &str) -> Result<bool, DockerError> {
    let output = docker::run_unchecked(
        &["volume", "inspect", volume],
        None,
        Duration::from_secs(30),
    )
    .await?;
    Ok(output.status == Some(0))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}
