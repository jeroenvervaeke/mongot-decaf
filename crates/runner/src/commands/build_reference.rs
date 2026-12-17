//! `runner build-reference`: the patched Java image of `reference.yaml`'s patchedImage.
//!
//! The public checkout cannot build the stamped community jar: its rule runs
//! `//scripts/deploy:apply_spi_service_overrides`, which the checkout does not contain. So this
//! builds the unstamped deploy jar of the patched checkout and copies the classes of the files
//! the patch touches into the official image's jar. Everything else in the image, the manifest
//! and the SPI service files included, stays the official image's own.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use clap::Args;
use runner::reference::Reference;
use tokio::process::Command;

const JAR_TARGET: &str = "//:mongot_community__non_stamped_deploy.jar";
const BUILT_JAR: &str = "mongot_community__non_stamped_deploy.jar";
const JAR_NAME: &str = "mongot_community_deploy.jar";
const SOURCE_ROOT: &str = "src/main/java/";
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
    let built = build_jar(&args.bazel, &checkout, &platform).await?;
    let context = std::path::absolute(args.work_dir.join("image"))?;
    if context.exists() {
        std::fs::remove_dir_all(&context)?;
    }
    std::fs::create_dir_all(&context)?;
    let official = reference.official_mongot(&platform)?;
    copy_official_jar(&official, &platform, &context).await?;
    let classes = patched_classes(&std::fs::read_to_string(&patch)?);
    anyhow::ensure!(!classes.is_empty(), "the patch touches no Java source");
    swap_classes(&built, &classes, &context).await?;
    write_dockerfile(&context, &official, &reference)?;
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

/// Builds the unstamped community deploy jar for `platform` and returns its path.
async fn build_jar(bazel: &str, checkout: &Path, platform: &str) -> anyhow::Result<PathBuf> {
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
            .arg(JAR_TARGET),
    )
    .await?;
    Ok(checkout.join("bazel-bin").join(BUILT_JAR))
}

/// Copies the official image's jar into the context.
async fn copy_official_jar(official: &str, platform: &str, context: &Path) -> anyhow::Result<()> {
    let label = runner::docker::owner_label();
    let created = runner::docker::run(&[
        "create",
        "--label",
        &label,
        "--platform",
        platform,
        official,
    ])
    .await?;
    let container = created.trim();
    let source = format!("{container}:{IMAGE_JAR}");
    let copied = run_step(Command::new("docker").args(["cp", &source]).arg(context)).await;
    runner::docker::run(&["rm", container]).await?;
    copied?;
    // The image's jar is read-only, and zip updates it in place.
    set_mode(&context.join(JAR_NAME), 0o644)
}

fn set_mode(path: &Path, mode: u32) -> anyhow::Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, mode);
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

/// The class files compiled from the Java sources the patch touches: `Name.class` and its
/// nested `Name$*.class`, as `unzip` patterns.
fn patched_classes(patch: &str) -> Vec<String> {
    patch
        .lines()
        .filter_map(|line| line.strip_prefix("+++ b/"))
        .filter_map(|path| path.strip_prefix(SOURCE_ROOT)?.strip_suffix(".java"))
        .flat_map(|class| [format!("{class}.class"), format!("{class}$*.class")])
        .collect()
}

/// Puts the classes of the built jar over those of the official jar in the context.
async fn swap_classes(built: &Path, classes: &[String], context: &Path) -> anyhow::Result<()> {
    let extracted = context.join("classes");
    // unzip exits 11 when a pattern matches nothing, which the `$*` patterns of classes
    // without nested classes do.
    let status = Command::new("unzip")
        .args(["-q", "-o"])
        .arg(built)
        .args(classes)
        .arg("-d")
        .arg(&extracted)
        .status()
        .await?;
    anyhow::ensure!(
        status.success() || status.code() == Some(11),
        "unzip of {} failed: {status}",
        built.display()
    );
    run_step(
        Command::new("zip")
            .current_dir(&extracted)
            .args(["-q", "-r"])
            .arg(context.join(JAR_NAME))
            .arg("."),
    )
    .await?;
    std::fs::remove_dir_all(&extracted)?;
    // The official jar's mode; COPY keeps it.
    set_mode(&context.join(JAR_NAME), 0o555)
}

/// The image definition: the official image with the patched jar and the label.
fn write_dockerfile(context: &Path, official: &str, reference: &Reference) -> anyhow::Result<()> {
    let dockerfile = format!(
        "FROM {official}\nCOPY {JAR_NAME} {IMAGE_JAR}\nLABEL {label}\n",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patched_classes_are_the_touched_java_sources() {
        let patch = "\
--- a/src/main/java/com/xgen/mongot/server/grpc/HealthManager.java
+++ b/src/main/java/com/xgen/mongot/server/grpc/HealthManager.java
--- a/src/main/java/com/xgen/mongot/server/http/BUILD
+++ b/src/main/java/com/xgen/mongot/server/http/BUILD
--- /dev/null
+++ b/src/main/java/com/xgen/mongot/server/http/TestOverrides.java
";
        assert_eq!(
            patched_classes(patch),
            [
                "com/xgen/mongot/server/grpc/HealthManager.class",
                "com/xgen/mongot/server/grpc/HealthManager$*.class",
                "com/xgen/mongot/server/http/TestOverrides.class",
                "com/xgen/mongot/server/http/TestOverrides$*.class",
            ]
        );
    }
}
