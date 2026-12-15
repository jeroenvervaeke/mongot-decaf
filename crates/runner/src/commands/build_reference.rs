//! `runner build-reference`: the patched Java image of `reference.yaml`'s patchedImage.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use clap::Args;
use runner::reference::Reference;
use tokio::process::Command;

const JAR_TARGET: &str = "//:mongot_community_deploy.jar";
const JAR_NAME: &str = "mongot_community_deploy.jar";
const IMAGE_JAR: &str = "/mongot-on-prem/bin/mongot_community_deploy.jar";
const PATCH: &str = "patches/test-overrides.patch";
/// Bazel's server and its workers size themselves from the host's memory without these, which
/// leaves too little for the rest of the machine.
const BAZEL_SERVER_HEAP: &str = "--host_jvm_args=-Xmx2g";
const BAZEL_RESOURCES: [&str; 2] = ["--local_resources=memory=3072", "--jobs=4"];

#[derive(Debug, Args)]
pub struct BuildReferenceArgs {
    /// The conformance directory with reference.yaml and the patch.
    #[arg(long, default_value = "conformance")]
    conformance: PathBuf,
    /// A mongot checkout that contains reference.yaml's commit.
    #[arg(long)]
    source: PathBuf,
    /// Where the patched checkout and the image context go.
    #[arg(long, default_value = "target/build-reference")]
    work_dir: PathBuf,
    /// The bazel (or bazelisk) executable.
    #[arg(long, default_value = "bazel")]
    bazel: String,
}

pub async fn run(args: BuildReferenceArgs) -> anyhow::Result<ExitCode> {
    let reference = Reference::load(&args.conformance.join("reference.yaml"))?;
    let platform = super::platform()?;
    let checkout = std::path::absolute(args.work_dir.join("mongot"))?;
    let patch = std::path::absolute(args.conformance.join(PATCH))?;
    prepare_checkout(&args.source, &checkout, &reference.mongot.commit, &patch).await?;
    let jar = build_jar(&args.bazel, &checkout, &platform, &reference).await?;
    let context = std::path::absolute(args.work_dir.join("image"))?;
    write_context(&context, &jar, &reference, &platform)?;
    let tag = reference.patched_mongot();
    run_step(
        Command::new("docker")
            .args(["build", "--platform", &platform, "--tag", &tag])
            .arg(&context),
    )
    .await?;
    println!("built {tag} ({platform})");
    Ok(ExitCode::SUCCESS)
}

/// A clean checkout of `commit` at `checkout` with the patch applied.
async fn prepare_checkout(
    source: &Path,
    checkout: &Path,
    commit: &str,
    patch: &Path,
) -> anyhow::Result<()> {
    if !checkout.join(".git").exists() {
        run_step(
            Command::new("git")
                .args(["clone", "--shared", "--no-checkout"])
                .arg(source)
                .arg(checkout),
        )
        .await?;
    }
    let git = |args: &[&str]| {
        let mut command = Command::new("git");
        command.arg("-C").arg(checkout).args(args);
        command
    };
    run_step(&mut git(&["fetch", "--quiet", "origin", commit])).await?;
    run_step(&mut git(&["reset", "--quiet", "--hard", commit])).await?;
    run_step(&mut git(&[
        "clean",
        "--quiet",
        "-fdx",
        "--exclude=/bazel-*",
    ]))
    .await?;
    run_step(git(&["apply", "--index"]).arg(patch)).await
}

/// Builds the community jar for `platform` and returns its path.
async fn build_jar(
    bazel: &str,
    checkout: &Path,
    platform: &str,
    reference: &Reference,
) -> anyhow::Result<PathBuf> {
    let bazel_platform = match platform {
        "linux/amd64" => "linux_x86_64",
        "linux/arm64" => "linux_aarch64",
        other => anyhow::bail!("no bazel platform for {other}"),
    };
    run_step(
        Command::new(bazel)
            .current_dir(checkout)
            .arg(BAZEL_SERVER_HEAP)
            .arg("build")
            .args(BAZEL_RESOURCES)
            .arg(format!("--platforms=//bazel/platforms:{bazel_platform}"))
            .arg(format!(
                "--embed_label={}",
                reference.mongot.patched_image.build_label
            ))
            .arg(JAR_TARGET),
    )
    .await?;
    Ok(checkout.join("bazel-bin").join(JAR_NAME))
}

/// An image context: the official image of `platform` with the patched jar and the label.
fn write_context(
    context: &Path,
    jar: &Path,
    reference: &Reference,
    platform: &str,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(context)?;
    std::fs::copy(jar, context.join(JAR_NAME))
        .with_context(|| format!("cannot copy {}", jar.display()))?;
    let dockerfile = format!(
        "FROM {official}\nCOPY --chmod=555 {JAR_NAME} {IMAGE_JAR}\nLABEL {label}\n",
        official = reference.official_mongot(platform)?,
        label = reference.mongot.patched_image.label,
    );
    std::fs::write(context.join("Dockerfile"), dockerfile)?;
    Ok(())
}

/// Runs a command with its output on the terminal and fails on a non-zero exit.
async fn run_step(command: &mut Command) -> anyhow::Result<()> {
    let shown = format!("{:?}", command.as_std());
    let status = command
        .status()
        .await
        .with_context(|| format!("cannot run {shown}"))?;
    anyhow::ensure!(status.success(), "{shown} failed: {status}");
    Ok(())
}
