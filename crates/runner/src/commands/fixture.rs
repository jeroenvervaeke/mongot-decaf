//! `runner fixture <name>`: runs `fixtures/<name>.yaml` and packs what it leaves behind.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use runner::fixture::{self, Recipe};
use runner::reference::Reference;
use runner::suite::Suite;

#[derive(Debug, Args)]
pub struct FixtureArgs {
    /// The fixture, as its path below conformance/fixtures without `.yaml`.
    name: String,
    /// The conformance directory with reference.yaml and the fixtures.
    #[arg(long, default_value = "conformance")]
    conformance: PathBuf,
    /// The mongot image that makes the fixture; defaults to the official image in reference.yaml.
    #[arg(long)]
    image: Option<String>,
    /// The mongod version from reference.yaml; defaults to the first.
    #[arg(long)]
    mongod_version: Option<String>,
    /// Prefix of container, volume and network names.
    #[arg(long, default_value = "cffx")]
    prefix: String,
}

pub async fn run(args: FixtureArgs) -> anyhow::Result<ExitCode> {
    runner::memory::check_jobs(1)?;
    let reference = Reference::load(&args.conformance.join("reference.yaml"))?;
    let image = match &args.image {
        Some(image) => image.clone(),
        None => reference.official_mongot(&super::platform()?)?,
    };
    let version = match &args.mongod_version {
        Some(v) => v.clone(),
        None => reference
            .mongod
            .versions
            .first()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("reference.yaml lists no mongod version"))?,
    };
    let fixtures_dir = args.conformance.join("fixtures");
    let recipe_path = fixture::recipe_path(&fixtures_dir, &args.name);
    let recipe = Recipe::load(&recipe_path)?.into_scenario(&args.name);
    let prefix = format!("{}-{}", args.prefix, std::process::id());
    let mut suite = Suite::start(
        &prefix,
        &reference.mongod(&version)?,
        &image,
        None,
        &args.conformance,
        1.0,
        runner::mongot::Cleanup::RemoveAll,
    )
    .await?;
    let produced = suite.produce_fixture(&recipe).await;
    suite.stop().await?;
    let produced = match produced {
        Ok(fixture) => fixture,
        Err(failure) => {
            println!(
                "FAIL {}\n  {}",
                args.name,
                super::check::indent(&failure.to_string())
            );
            return Ok(ExitCode::FAILURE);
        }
    };
    let archive = fixture::archive_path(&fixtures_dir, &args.name);
    std::fs::write(&archive, produced.encode()?)?;
    let produced_by = produced_by(&image).await?;
    write_produced_by(&recipe_path, &produced_by)?;
    let documents: usize = produced.catalog.values().map(Vec::len).sum();
    println!(
        "wrote {} ({} bytes of data, {documents} catalog documents) with {produced_by}",
        archive.display(),
        produced.data.len()
    );
    Ok(ExitCode::SUCCESS)
}

/// The image with its digest: the reference as given when it names a digest, otherwise the
/// local image id.
async fn produced_by(image: &str) -> anyhow::Result<String> {
    if image.contains("@sha256:") {
        return Ok(image.to_owned());
    }
    let id = runner::docker::run(&["image", "inspect", "--format", "{{.Id}}", image]).await?;
    Ok(format!("{image}@{}", id.trim()))
}

/// Sets the recipe's `producedBy` value and keeps the rest of the file as it is.
fn write_produced_by(path: &std::path::Path, value: &str) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let pattern = fancy_regex::Regex::new(r#"(?m)^producedBy:[ \t]*("[^"]*"|\S+)"#)?;
    if !pattern.is_match(&text)? {
        anyhow::bail!("{} has no producedBy line", path.display());
    }
    let updated = pattern.replace(&text, format!("producedBy: \"{value}\"").as_str());
    std::fs::write(path, updated.as_bytes())?;
    Ok(())
}
