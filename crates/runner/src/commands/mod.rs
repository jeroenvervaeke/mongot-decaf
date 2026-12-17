mod build_reference;
mod check;
mod coverage;
mod fixture;
mod image_check;
mod inventory;
mod list;
mod record;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use runner::docker::{self, Owners};
use runner::reference::Reference;
use runner::scenario::Tag;
use runner::suite::Selection;

/// Runs the mongot conformance scenarios against a mongot image.
#[derive(Debug, Parser)]
#[command(name = "runner", version)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run scenarios and check them, goldens included.
    Check(check::CheckArgs),
    /// Run scenarios twice against the reference image and write their goldens.
    Record(record::RecordArgs),
    /// List the selected scenarios without running them.
    List(Common),
    /// Check that a candidate image is a drop-in replacement for the reference image.
    ImageCheck(image_check::ImageCheckArgs),
    /// Build the patched Java image that accepts --internalTestOverrides.
    BuildReference(build_reference::BuildReferenceArgs),
    /// Run a fixture recipe and pack the data directory and catalog it leaves behind.
    Fixture(fixture::FixtureArgs),
    /// JaCoCo coverage of the Java mongot under the suite.
    Coverage(coverage::CoverageArgs),
    /// Check that every error message, error code and parser field of the Java source is in a
    /// scenario or explained in COVERAGE.md.
    Inventory(inventory::InventoryArgs),
}

/// Options every command shares.
#[derive(Debug, Args)]
pub struct Common {
    /// The conformance directory: scenarios, goldens, base-config.yaml and reference.yaml.
    #[arg(long, default_value = "conformance")]
    conformance: PathBuf,
    /// The mongot image; defaults to the official image pinned in reference.yaml.
    #[arg(long)]
    image: Option<String>,
    /// The image for scenarios that use feature flags or hooks. Defaults to --image when given,
    /// otherwise to the image `build-reference` builds. It must carry reference.yaml's
    /// patchedImage.label.
    #[arg(long)]
    overrides_image: Option<String>,
    /// The mongod version from reference.yaml; defaults to the first one.
    #[arg(long)]
    mongod_version: Option<String>,
    /// Only scenario files whose name contains this text. Repeatable.
    #[arg(long = "file")]
    files: Vec<String>,
    /// Only this scenario id, or ids starting with the text before a trailing `*`. Repeatable.
    #[arg(long = "id")]
    ids: Vec<String>,
    /// Skip scenarios with this tag. Repeatable.
    #[arg(long = "skip-tag", value_enum)]
    skip_tags: Vec<Tag>,
    /// Shuffle the scenario order with this seed.
    #[arg(long)]
    seed: Option<u64>,
    /// Prefix of container, volume and network names.
    #[arg(long, default_value = "cf")]
    prefix: String,
    /// Multiplies every wait timeout.
    #[arg(long, default_value_t = 1.0)]
    timeout_factor: f64,
    /// Leave a failed scenario's mongot container running, not only its volumes.
    #[arg(long)]
    keep_failed: bool,
    /// How many independent replica sets run scenarios at once.
    #[arg(long, default_value_t = 1)]
    jobs: usize,
    /// A docker volume every mongot mounts at /coverage, for the JaCoCo agent of the image
    /// `runner build-reference --coverage` builds. Coverage runs never count for the gate.
    #[arg(long)]
    coverage: Option<String>,
}

impl Cli {
    /// Runs the command. Docker resources of runners that are gone are removed first, which
    /// includes what `--keep-failed` kept. A run that finishes removes its own resources itself;
    /// after an error or a signal they are removed here.
    pub async fn run(self) -> anyhow::Result<ExitCode> {
        if let Command::List(_) = self.command {
            return self.dispatch().await;
        }
        let stale = docker::remove_owned(Owners::Gone).await?;
        if stale > 0 {
            eprintln!("removed {stale} docker resources left by runners that are gone");
        }
        tokio::select! {
            result = self.dispatch() => {
                if result.is_err() {
                    docker::remove_owned(Owners::Me).await?;
                }
                result
            }
            signal = shutdown_signal() => {
                signal?;
                eprintln!("interrupted, removing this run's containers");
                docker::remove_owned(Owners::Me).await?;
                Ok(ExitCode::from(130))
            }
        }
    }

    async fn dispatch(self) -> anyhow::Result<ExitCode> {
        match self.command {
            Command::Check(args) => check::run(args).await,
            Command::Record(args) => record::run(args).await,
            Command::List(common) => list::run(&common),
            Command::ImageCheck(args) => image_check::run(args).await,
            Command::BuildReference(args) => build_reference::run(args).await,
            Command::Coverage(args) => coverage::run(args).await,
            Command::Inventory(args) => inventory::run(args).await,
            Command::Fixture(args) => fixture::run(args).await,
        }
    }
}

/// The scenarios to run and how to start the environments.
struct Prepared {
    config: runner::pool::PoolConfig,
    mongod_version: String,
    scenarios: Vec<runner::scenario::Scenario>,
    skipped: usize,
}

/// The resolved images and selection of a command.
struct Resolved {
    mongot_image: String,
    overrides_image: String,
    /// reference.yaml's patchedImage.label as key and value.
    overrides_label: (String, String),
    mongod_image: String,
    mongod_version: String,
    selection: Selection,
}

impl Common {
    fn resolve(&self) -> anyhow::Result<Resolved> {
        let reference = Reference::load(&self.conformance.join("reference.yaml"))?;
        let mongod_version = match &self.mongod_version {
            Some(v) => v.clone(),
            None => reference
                .mongod
                .versions
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("reference.yaml lists no mongod version"))?,
        };
        let mongot_image = match &self.image {
            Some(image) => image.clone(),
            None => reference.official_mongot(&platform()?)?,
        };
        let overrides_image = match (&self.overrides_image, &self.image) {
            (Some(image), _) | (None, Some(image)) => image.clone(),
            (None, None) => reference.patched_mongot(),
        };
        let (key, value) = reference.overrides_label()?;
        Ok(Resolved {
            overrides_image,
            overrides_label: (key.to_owned(), value.to_owned()),
            mongot_image,
            mongod_image: reference.mongod(&mongod_version)?,
            selection: Selection {
                files: self.files.clone(),
                ids: self.ids.clone(),
                skip_tags: self.skip_tags.clone(),
                mongod_version: mongod_version.clone(),
                seed: self.seed,
            },
            mongod_version,
        })
    }

    /// Resolves the images and selects the scenarios.
    async fn prepare(&self) -> anyhow::Result<Prepared> {
        runner::memory::check_jobs(self.jobs)?;
        let resolved = self.resolve()?;
        let (key, value) = &resolved.overrides_label;
        let overrides_image =
            if runner::image::has_label(&resolved.overrides_image, key, value).await? {
                Some(resolved.overrides_image)
            } else {
                eprintln!(
                    "{} has no label {key}={value}: scenarios that use feature flags or hooks fail",
                    resolved.overrides_image
                );
                None
            };
        let mut scenarios = Vec::new();
        let mut skipped = 0;
        for selected in runner::suite::select(&self.scenarios_dir(), &resolved.selection)? {
            match selected {
                runner::suite::Selected::Run(s) => scenarios.push(*s),
                runner::suite::Selected::Skipped { .. } => skipped += 1,
            }
        }
        Ok(Prepared {
            config: runner::pool::PoolConfig {
                prefix: self.run_prefix(),
                mongod_image: resolved.mongod_image,
                mongot_image: resolved.mongot_image,
                overrides_image,
                conformance_dir: self.conformance.clone(),
                timeout_factor: self.timeout_factor,
                on_failure: self.on_failure(),
                coverage_volume: self.coverage.clone(),
            },
            mongod_version: resolved.mongod_version,
            scenarios,
            skipped,
        })
    }

    fn on_failure(&self) -> runner::mongot::Cleanup {
        if self.keep_failed {
            runner::mongot::Cleanup::KeepAll
        } else {
            runner::mongot::Cleanup::KeepVolumes
        }
    }

    fn scenarios_dir(&self) -> PathBuf {
        self.conformance.join("scenarios")
    }

    /// A per-process prefix, so two runs on one machine do not share containers.
    fn run_prefix(&self) -> String {
        format!("{}-{}", self.prefix, std::process::id())
    }
}

/// Resolves on Ctrl-C or SIGTERM.
async fn shutdown_signal() -> std::io::Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        interrupted = tokio::signal::ctrl_c() => interrupted,
        _ = terminate.recv() => Ok(()),
    }
}

/// The docker platform of this machine.
pub(super) fn platform() -> anyhow::Result<String> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("linux/amd64".to_owned()),
        "aarch64" => Ok("linux/arm64".to_owned()),
        other => anyhow::bail!("no pinned image for architecture {other}"),
    }
}
