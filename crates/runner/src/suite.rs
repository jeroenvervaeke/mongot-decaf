//! Selects scenarios and runs them against one environment.

use std::path::{Path, PathBuf};

use rand::SeedableRng;
use rand::seq::SliceRandom;

use crate::executor::{Environment, Goldens, Images, ScenarioResult};
use crate::goldens::{self, ScenarioGoldens};
use crate::mongot::ConformanceFile;
use crate::proxy::Proxy;
use crate::replset::ReplicaSet;
use crate::scenario::{Scenario, Tag, load_dir};

/// Which scenarios to run.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// Substrings of file names; empty means every file.
    pub files: Vec<String>,
    /// Scenario ids or id prefixes ending in `*`; empty means every scenario.
    pub ids: Vec<String>,
    pub skip_tags: Vec<Tag>,
    /// The mongod version, for `minVersion`.
    pub mongod_version: String,
    /// Shuffles the order with this seed; `None` keeps file order.
    pub seed: Option<u64>,
}

/// A scenario chosen to run, or skipped and why.
pub enum Selected {
    Run(Box<Scenario>),
    Skipped { id: String, reason: String },
}

/// The suite cannot start.
#[derive(Debug, thiserror::Error)]
pub enum SuiteError {
    #[error(transparent)]
    Load(#[from] crate::scenario::LoadError),
    #[error(transparent)]
    Goldens(#[from] goldens::GoldenError),
    #[error("cannot start the replica set: {0}")]
    ReplicaSet(#[from] crate::replset::StartError),
    #[error(transparent)]
    Docker(#[from] crate::docker::DockerError),
    #[error(transparent)]
    Proxy(#[from] crate::proxy::BindError),
    #[error("cannot load the proxy's TLS material: {0}")]
    ProxyTls(#[from] crate::proxy::TlsError),
    #[error("cannot read the certificates in {0}: {1}")]
    Certs(String, std::io::Error),
    #[error("fixtures/certs has no {0}")]
    MissingCert(&'static str),
    #[error(transparent)]
    Embedding(#[from] crate::embedding::ListenError),
    #[error("cannot read {0}: {1}")]
    BaseConfig(PathBuf, String),
    #[error("invalid version {0}")]
    Version(String),
}

/// Loads every scenario under `dir` and applies the selection.
pub fn select(dir: &Path, selection: &Selection) -> Result<Vec<Selected>, SuiteError> {
    let mut chosen = Vec::new();
    for (path, file) in load_dir(dir)? {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !selection.files.is_empty() && !selection.files.iter().any(|f| name.contains(f.as_str()))
        {
            continue;
        }
        for scenario in file.scenarios {
            if !selection.ids.is_empty()
                && !selection
                    .ids
                    .iter()
                    .any(|pattern| id_matches(pattern, &scenario.id))
            {
                continue;
            }
            chosen.push(classify(scenario, selection)?);
        }
    }
    if let Some(seed) = selection.seed {
        chosen.shuffle(&mut rand::rngs::StdRng::seed_from_u64(seed));
    }
    Ok(chosen)
}

/// The base config, the replica set, the proxy and the images of one run.
pub struct Suite {
    env: Environment,
    goldens_dir: PathBuf,
}

impl Suite {
    /// Starts a replica set from `mongod_image` and a proxy in front of it.
    pub async fn start(
        prefix: &str,
        mongod_image: &str,
        mongot_image: &str,
        overrides_image: Option<&str>,
        conformance_dir: &Path,
        timeout_factor: f64,
        on_failure: crate::mongot::Cleanup,
    ) -> Result<Self, SuiteError> {
        let base_path = conformance_dir.join("base-config.yaml");
        let base_text = std::fs::read_to_string(&base_path)
            .map_err(|e| SuiteError::BaseConfig(base_path.clone(), e.to_string()))?;
        let base_config = serde_norway::from_str(&base_text)
            .map_err(|e| SuiteError::BaseConfig(base_path, e.to_string()))?;
        let certs_dir = conformance_dir.join(CERTS_DIR);
        let certs = read_certs(&certs_dir)?;
        let member_tls = crate::replset::MemberTls {
            server_pem: text_of(&certs, "mongod.pem")?,
            ca_pem: text_of(&certs, "ca.pem")?,
        };
        let replset = ReplicaSet::start(prefix, mongod_image, Some(&member_tls)).await?;
        let gateway = crate::docker::network_gateway(replset.network()).await?;
        let upstreams = replset
            .members()
            .iter()
            .map(|m| std::net::SocketAddr::from(([127, 0, 0, 1], m.host_port)))
            .collect();
        let proxy_tls = crate::proxy::ProxyTls::load(&certs_dir)?;
        let proxy = Proxy::start(
            &gateway,
            replset.internal_hosts(),
            upstreams,
            Some(proxy_tls),
        )
        .await?;
        let embedding = crate::embedding::Provider::start(&gateway).await?;
        let images = Images {
            mongot: mongot_image.to_owned(),
            overrides: overrides_image.map(str::to_owned),
            helper: mongod_image.to_owned(),
        };
        let services = crate::executor::Services {
            replset,
            proxy,
            embedding,
            gateway,
        };
        let env = Environment::new(
            services,
            images,
            base_config,
            certs,
            conformance_dir.join("fixtures"),
            timeout_factor,
            on_failure,
        );
        Ok(Self {
            env,
            goldens_dir: conformance_dir.join("goldens"),
        })
    }

    /// Mounts `volume` into every mongot this suite starts, for the coverage agent's data.
    pub fn mount_coverage(&mut self, volume: Option<String>) {
        self.env.coverage_volume = volume;
    }

    /// Runs one scenario, checking `$$golden` against the committed goldens.
    pub async fn check(&mut self, scenario: &Scenario) -> Result<ScenarioResult, SuiteError> {
        let goldens = goldens::read(&self.goldens_dir, &scenario.id)?;
        Ok(self.env.run(scenario, Goldens::Check(&goldens)).await)
    }

    /// Runs one scenario and returns the golden values it saw.
    pub async fn record(&mut self, scenario: &Scenario) -> ScenarioResult {
        self.env.run(scenario, Goldens::Record).await
    }

    pub fn write_goldens(&self, id: &str, goldens: &ScenarioGoldens) -> Result<(), SuiteError> {
        Ok(goldens::write(&self.goldens_dir, id, goldens)?)
    }

    /// Runs a fixture recipe and returns what it left in the data volume and the catalog.
    pub async fn produce_fixture(
        &mut self,
        recipe: &Scenario,
    ) -> Result<crate::fixture::Fixture, crate::executor::StepFailure> {
        self.env.produce_fixture(recipe).await
    }

    /// Starts the mongot image as a user would and waits until it is healthy.
    pub async fn drop_in_start(
        &mut self,
    ) -> Result<std::time::Duration, crate::executor::DropInError> {
        self.env.drop_in_start().await
    }

    /// Removes the replica set and its network.
    pub async fn stop(self) -> Result<(), SuiteError> {
        let Environment { replset, proxy, .. } = self.env;
        drop(proxy);
        Ok(replset.destroy().await?)
    }
}

fn classify(scenario: Scenario, selection: &Selection) -> Result<Selected, SuiteError> {
    if let Some(tag) = selection.skip_tags.iter().find(|t| scenario.has_tag(**t)) {
        return Ok(Selected::Skipped {
            id: scenario.id,
            reason: format!("tag {tag:?}"),
        });
    }
    if let Some(min) = &scenario.setup.mongod.min_version {
        let older = version_less(&selection.mongod_version, min).map_err(|e| {
            SuiteError::Version(format!("{} or {min}: {e}", selection.mongod_version))
        })?;
        if older {
            return Ok(Selected::Skipped {
                id: scenario.id,
                reason: format!("needs mongod {min}"),
            });
        }
    }
    Ok(Selected::Run(Box::new(scenario)))
}

fn id_matches(pattern: &str, id: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => id.starts_with(prefix),
        None => id == pattern,
    }
}

/// Whether version `a` is older than `b`, comparing dotted numbers; missing parts count as 0.
fn version_less(a: &str, b: &str) -> Result<bool, std::num::ParseIntError> {
    let parse = |v: &str| {
        v.split('.')
            .map(str::parse)
            .collect::<Result<Vec<u64>, _>>()
    };
    let (a, b) = (parse(a)?, parse(b)?);
    let len = a.len().max(b.len());
    let pad = |v: Vec<u64>| -> Vec<u64> {
        v.into_iter()
            .chain(std::iter::repeat(0))
            .take(len)
            .collect()
    };
    Ok(pad(a) < pad(b))
}

/// The test certificates, relative to the conformance directory.
const CERTS_DIR: &str = "fixtures/certs";

/// The certificate files of `dir`, as files of `/conformance/fixtures/certs`.
fn read_certs(dir: &Path) -> Result<Vec<ConformanceFile>, SuiteError> {
    let shown = || dir.display().to_string();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| SuiteError::Certs(shown(), e))? {
        let path = entry.map_err(|e| SuiteError::Certs(shown(), e))?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(".sh") {
            continue;
        }
        files.push(ConformanceFile {
            path: format!("{CERTS_DIR}/{name}"),
            content: std::fs::read(&path).map_err(|e| SuiteError::Certs(shown(), e))?,
            // Keys and the key password are owner-only, as mongot demands of a password file
            // (SecretsParser.java:30).
            mode: 0o600,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn text_of(certs: &[ConformanceFile], name: &'static str) -> Result<String, SuiteError> {
    let path = format!("{CERTS_DIR}/{name}");
    certs
        .iter()
        .find(|f| f.path == path)
        .map(|f| String::from_utf8_lossy(&f.content).into_owned())
        .ok_or(SuiteError::MissingCert(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case("8.0.40", "8.1", true)]
    #[case("9.0.9", "8.1", false)]
    #[case("8.1", "8.1.0", false)]
    #[case("8.0", "8.0.1", true)]
    fn compares_dotted_versions(#[case] a: &str, #[case] b: &str, #[case] less: bool) {
        assert_eq!(version_less(a, b).unwrap(), less);
    }

    #[rstest::rstest]
    #[case("transport.hello.*", "transport.hello.basic", true)]
    #[case("transport.hello.basic", "transport.hello.basic", true)]
    #[case("transport.hello", "transport.hello.basic", false)]
    fn ids_match_exactly_or_by_prefix(
        #[case] pattern: &str,
        #[case] id: &str,
        #[case] matches: bool,
    ) {
        assert_eq!(id_matches(pattern, id), matches);
    }
}
