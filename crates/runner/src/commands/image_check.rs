//! `runner image-check`: the drop-in contract of chapter 17.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use runner::image::{self, PlatformImage};
use runner::reference::Reference;
use runner::suite::Suite;

#[derive(Debug, Args)]
pub struct ImageCheckArgs {
    /// The conformance directory with reference.yaml and base-config.yaml.
    #[arg(long, default_value = "conformance")]
    conformance: PathBuf,
    /// The reference image; defaults to the official image pinned in reference.yaml.
    #[arg(long)]
    reference: Option<String>,
    /// The candidate image; defaults to the official image pinned in reference.yaml.
    #[arg(long)]
    candidate: Option<String>,
    /// The mongod version from reference.yaml the start check connects to; defaults to the first.
    #[arg(long)]
    mongod_version: Option<String>,
    /// Prefix of container, volume and network names.
    #[arg(long, default_value = "cf")]
    prefix: String,
}

pub async fn run(args: ImageCheckArgs) -> anyhow::Result<ExitCode> {
    let reference = Reference::load(&args.conformance.join("reference.yaml"))?;
    let mut problems = 0_usize;
    for platform in reference.mongot.official_image.digests.keys() {
        let reference_image = image_for(&reference, args.reference.as_deref(), platform)?;
        let candidate_image = image_for(&reference, args.candidate.as_deref(), platform)?;
        let expected = image::inspect(&reference_image, platform).await?;
        let found = match image::inspect(&candidate_image, platform).await {
            Ok(found) => found,
            Err(e) => {
                println!("FAIL {platform}: {e}");
                problems += 1;
                continue;
            }
        };
        problems += report_config(&expected, &found);
    }

    let native = super::platform()?;
    let candidate = image_for(&reference, args.candidate.as_deref(), &native)?;
    // Inspecting other platforms may have replaced a tag with a foreign image; pull it back.
    image::inspect(&candidate, &native).await?;
    let version = match &args.mongod_version {
        Some(v) => v.clone(),
        None => reference
            .mongod
            .versions
            .first()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("reference.yaml lists no mongod version"))?,
    };
    let prefix = format!("{}-{}", args.prefix, std::process::id());
    let mut suite = Suite::start(
        &prefix,
        &reference.mongod(&version)?,
        &candidate,
        None,
        &args.conformance,
        1.0,
        runner::mongot::Cleanup::RemoveAll,
    )
    .await?;
    let started = suite.drop_in_start().await;
    suite.stop().await?;
    match started {
        Ok(took) => println!(
            "PASS {native} start: /health answered 200 after {:.1}s with the image's own entrypoint",
            took.as_secs_f64()
        ),
        Err(e) => {
            println!("FAIL {native} start: {e}");
            problems += 1;
        }
    }

    if problems == 0 {
        println!("image-check passed: {candidate} is a drop-in replacement");
        Ok(ExitCode::SUCCESS)
    } else {
        println!("image-check failed with {problems} problems");
        Ok(ExitCode::FAILURE)
    }
}

/// The image given on the command line, or the official image pinned for `platform`.
fn image_for(reference: &Reference, given: Option<&str>, platform: &str) -> anyhow::Result<String> {
    match given {
        Some(image) => Ok(image.to_owned()),
        None => Ok(reference.official_mongot(platform)?),
    }
}

/// Prints the config comparison of one platform and returns the number of differences.
fn report_config(expected: &PlatformImage, found: &PlatformImage) -> usize {
    let differences = image::differences(&expected.config, &found.config);
    if differences.is_empty() {
        println!(
            "PASS {} config: entrypoint, cmd, user, working directory, volumes and ports match",
            found.platform
        );
    }
    for d in &differences {
        println!(
            "FAIL {} config: {} is {}, the reference has {}",
            found.platform, d.property, d.candidate, d.reference
        );
    }
    differences.len()
}
