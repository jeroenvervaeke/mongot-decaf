//! The benchmark environment: the conformance runner's replica set and mongot container manager,
//! without the proxy, so mongot connects to the members directly.

mod index;
mod resources;
mod snapshot;

use std::path::Path;
use std::time::{Duration, Instant};

use runner::config::{self, Placeholders};
use runner::docker::DockerError;
use runner::grpc::GrpcClient;
use runner::mongot::{self, ConformanceFile, Mongot, MongotSpec, Ports};
use runner::replset::{MONGOD_PORT, MONGOT_PASSWORD, ReplicaSet};
use serde_norway::Value;

pub use index::{IndexError, IndexTarget};
pub use index::{create as create_index, status as index_status, wait_status};
pub use resources::{ResourceSample, ResourceSampler, ResourceSummary, SamplerError, summarize};
pub use snapshot::{SNAPSHOT_LABEL, Snapshot, SnapshotError, exists as snapshot_exists};

use crate::session::Container;

/// The password file of the `mongotUser`, in the `/conformance` volume.
const PASSWORD_FILE: &str = "pwfile";
/// How long mongot may take to open its gRPC port.
const PORT_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a query or command may take before it counts as timed out.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The replica set and what every mongot of the session is started with.
pub struct BenchEnv {
    replset: ReplicaSet,
    prefix: String,
    helper_image: String,
    base_config: Value,
    docker_args: Vec<String>,
}

/// A running mongot's ports and client, and how long it took to open its gRPC port.
pub struct Running {
    pub ports: Ports,
    pub client: GrpcClient,
    pub port_open: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("cannot read {0}: {1}")]
    BaseConfig(std::path::PathBuf, String),
    #[error("cannot start the replica set: {0}")]
    ReplicaSet(#[from] runner::replset::StartError),
}

#[derive(Debug, thiserror::Error)]
pub enum MongotError {
    #[error(transparent)]
    Docker(#[from] DockerError),
    #[error("cannot render the config: {0}")]
    Config(serde_norway::Error),
    #[error("mongot exited before opening its gRPC port")]
    Exited,
    #[error("mongot did not open its gRPC port within {0:?}")]
    PortTimeout(Duration),
}

impl BenchEnv {
    /// Starts the replica set from `mongod_image`. Every mongot gets `container`'s limits.
    pub async fn start(
        prefix: &str,
        mongod_image: &str,
        conformance_dir: &Path,
        container: &Container,
    ) -> Result<Self, StartError> {
        let base_path = conformance_dir.join("base-config.yaml");
        let text = std::fs::read_to_string(&base_path)
            .map_err(|e| StartError::BaseConfig(base_path.clone(), e.to_string()))?;
        let base_config = serde_norway::from_str(&text)
            .map_err(|e| StartError::BaseConfig(base_path, e.to_string()))?;
        let replset = ReplicaSet::start(prefix, mongod_image, None).await?;
        Ok(Self {
            replset,
            prefix: prefix.to_owned(),
            helper_image: mongod_image.to_owned(),
            base_config,
            docker_args: vec![
                "--cpus".to_owned(),
                container.cpus.to_string(),
                "--memory".to_owned(),
                container.memory.clone(),
            ],
        })
    }

    pub fn replset(&self) -> &ReplicaSet {
        &self.replset
    }

    pub fn replset_mut(&mut self) -> &mut ReplicaSet {
        &mut self.replset
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn helper_image(&self) -> &str {
        &self.helper_image
    }

    /// Creates a mongot container's volumes, named `<prefix>-<name>`. Nothing runs yet.
    pub async fn create_mongot(&self, name: &str, image: &str) -> Result<Mongot, DockerError> {
        let mongot = Mongot::create(MongotSpec {
            ending: runner::mongot::Ending::Kill,
            image: image.to_owned(),
            helper_image: self.helper_image.clone(),
            name: format!("{}-{name}", self.prefix),
            network: self.replset.network().to_owned(),
            hosts: Vec::new(),
            args: Vec::new(),
            docker_args: self.docker_args.clone(),
        })
        .await?;
        mongot
            .write_conformance_files(&[ConformanceFile {
                path: PASSWORD_FILE.to_owned(),
                content: MONGOT_PASSWORD.as_bytes().to_vec(),
                mode: 0o600,
            }])
            .await?;
        Ok(mongot)
    }

    /// Starts mongot as a user does, with the base config and `overlay` merged over it, and
    /// waits until its gRPC port answers.
    pub async fn start_mongot(
        &self,
        mongot: &mut Mongot,
        overlay: Option<&Value>,
    ) -> Result<Running, MongotError> {
        let yaml = self.render_config(overlay)?;
        let started = Instant::now();
        let ports = mongot.start_as_user(yaml.as_bytes()).await?;
        let address = format!("127.0.0.1:{}", ports.grpc);
        loop {
            let mut probe = GrpcClient::new(address.clone(), Duration::from_secs(2));
            if matches!(probe.health(&[], "").await, Ok(Ok(_))) {
                break;
            }
            if !mongot.is_running().await? {
                return Err(MongotError::Exited);
            }
            if started.elapsed() > PORT_TIMEOUT {
                return Err(MongotError::PortTimeout(PORT_TIMEOUT));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let port_open = started.elapsed();
        Ok(Running {
            ports,
            client: GrpcClient::new(address, REQUEST_TIMEOUT),
            port_open,
        })
    }

    /// Removes the replica set and its network.
    pub async fn destroy(self) -> Result<(), DockerError> {
        self.replset.destroy().await
    }

    fn render_config(&self, overlay: Option<&Value>) -> Result<String, MongotError> {
        let merged = match overlay {
            Some(overlay) => config::deep_merge(self.base_config.clone(), overlay.clone()),
            None => self.base_config.clone(),
        };
        let placeholders = Placeholders {
            seed_list: self
                .replset
                .members()
                .iter()
                .map(|m| format!("{}:{MONGOD_PORT}", m.alias))
                .collect(),
            values: [
                ("<dataDir>", mongot::DATA_DIR.to_owned()),
                (
                    "<passwordFile>",
                    format!("{}/{PASSWORD_FILE}", mongot::CONFORMANCE_DIR),
                ),
                ("<grpcPort>", mongot::GRPC_PORT.to_string()),
                ("<healthPort>", mongot::HEALTH_PORT.to_string()),
                ("<metricsPort>", mongot::METRICS_PORT.to_string()),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
        };
        config::to_yaml(&placeholders.fill_value(merged)).map_err(MongotError::Config)
    }
}
