//! `runner coverage`: JaCoCo coverage of the Java mongot under the suite (chapter 17, "Knowing
//! the suite is complete").
//!
//! `build` makes a coverage variant of the patched image: the same image with the JaCoCo agent,
//! loaded through `JAVA_TOOL_OPTIONS`, writing to `/coverage/jacoco.exec`. `check --coverage
//! <volume>` with that image as `--image` and `--overrides-image` mounts the volume into every
//! mongot and stops each one with SIGTERM, so the agent writes its data at shutdown. `report`
//! turns the data into CSV, XML and HTML reports, and a summary per package.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use clap::{Args, Subcommand};
use runner::reference::Reference;
use sha2::Digest;
use tokio::process::Command;

/// JaCoCo 0.8.16. It reads Java 21 class files (from 0.8.11 on), and the image runs
/// Temurin 21.0.11. Checksums are those of Maven Central's files, checked against its `.sha1`.
const AGENT_URL: &str = "https://repo1.maven.org/maven2/org/jacoco/org.jacoco.agent/0.8.16/org.jacoco.agent-0.8.16-runtime.jar";
const AGENT_SHA256: &str = "37ae2f374ad77e85c59c6e5b46565226c3ac3cb460ac19de0bcb844ac2f43e33";
const CLI_URL: &str = "https://repo1.maven.org/maven2/org/jacoco/org.jacoco.cli/0.8.16/org.jacoco.cli-0.8.16-nodeps.jar";
const CLI_SHA256: &str = "1f2a806225623fbd9f53d1ee0e42a6975323de0adebe01c12fc464ed147d756a";
const AGENT: &str = "/jacoco/jacocoagent.jar";
const CLI: &str = "/jacoco/jacococli.jar";
const JAVA: &str = "/mongot-on-prem/bin/jdk/bin/java";
const IMAGE_JAR: &str = "/mongot-on-prem/bin/mongot_community_deploy.jar";
const JAR: &str = "/mongot-on-prem/bin/jdk/bin/jar";
/// The package root of mongot's own classes in the deploy jar.
const CLASSES: &str = "com/xgen";
const EXEC_FILE: &str = "jacoco.exec";
/// The packages chapter 17 measures, as JaCoCo names them.
const PACKAGES: [&str; 6] = [
    "com.xgen.mongot.server",
    "com.xgen.mongot.index.query",
    "com.xgen.mongot.index.lucene.query",
    "com.xgen.mongot.replication",
    "com.xgen.mongot.cursor",
    "com.xgen.mongot.config",
];

#[derive(Debug, Args)]
pub struct CoverageArgs {
    #[command(subcommand)]
    command: CoverageCommand,
    /// The conformance directory with reference.yaml.
    #[arg(long, default_value = "conformance", global = true)]
    conformance: PathBuf,
}

#[derive(Debug, Subcommand)]
enum CoverageCommand {
    /// Build the coverage variant of the patched image.
    Build,
    /// Create an empty coverage volume that every mongot can write to.
    Volume { name: String },
    /// Write the reports of the data in a coverage volume.
    Report(ReportArgs),
}

#[derive(Debug, Args)]
struct ReportArgs {
    /// The coverage volume `check --coverage` used.
    #[arg(long)]
    volume: String,
    /// The mongot checkout at reference.yaml's commit, for the HTML source view.
    #[arg(long)]
    source: PathBuf,
    /// Where the reports go.
    #[arg(long, default_value = "target/coverage")]
    out: PathBuf,
}

pub async fn run(args: CoverageArgs) -> anyhow::Result<ExitCode> {
    let reference = Reference::load(&args.conformance.join("reference.yaml"))?;
    match args.command {
        CoverageCommand::Build => build(&reference).await?,
        CoverageCommand::Volume { name } => volume(&reference, &name).await?,
        CoverageCommand::Report(report_args) => report(&reference, &report_args).await?,
    }
    Ok(ExitCode::SUCCESS)
}

/// The local tag of the coverage image.
pub fn coverage_image(reference: &Reference) -> String {
    reference
        .patched_mongot()
        .replacen("/test-overrides:", "/coverage:", 1)
}

async fn build(reference: &Reference) -> anyhow::Result<()> {
    let patched = reference.patched_mongot();
    let tag = coverage_image(reference);
    let context = std::path::absolute("target/coverage-image")?;
    std::fs::create_dir_all(&context)?;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()?;
    for (url, sha256, name) in [
        (AGENT_URL, AGENT_SHA256, "jacocoagent.jar"),
        (CLI_URL, CLI_SHA256, "jacococli.jar"),
    ] {
        download(&http, url, sha256, &context.join(name)).await?;
    }
    let dockerfile = format!(
        "FROM {patched}\n\
         COPY jacocoagent.jar {AGENT}\n\
         COPY jacococli.jar {CLI}\n\
         ENV JAVA_TOOL_OPTIONS=-javaagent:{AGENT}=destfile={dir}/{EXEC_FILE},append=true,includes=com.xgen.*\n\
         LABEL conformance.coverage=1\n",
        dir = runner::executor::COVERAGE_DIR,
    );
    std::fs::write(context.join("Dockerfile"), dockerfile)?;
    let status = Command::new("docker")
        .args(["build", "--tag", &tag])
        .arg(&context)
        .status()
        .await
        .context("cannot run docker build")?;
    anyhow::ensure!(status.success(), "docker build failed: {status}");
    println!("built {tag}");
    Ok(())
}

/// Downloads `url` to `target`, readable by every user, and checks its sha256.
async fn download(
    http: &reqwest::Client,
    url: &str,
    sha256: &str,
    target: &std::path::Path,
) -> anyhow::Result<()> {
    let bytes = http
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let actual = hex::encode(sha2::Sha256::digest(&bytes));
    anyhow::ensure!(
        actual == sha256,
        "{url} has sha256 {actual}, expected {sha256}"
    );
    std::fs::write(target, &bytes)?;
    let mut permissions = std::fs::metadata(target)?.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o644);
    std::fs::set_permissions(target, permissions)?;
    Ok(())
}

/// The volume is not labelled as the runner's, so runs leave it and its data alone.
async fn volume(reference: &Reference, name: &str) -> anyhow::Result<()> {
    runner::docker::run(&["volume", "create", name]).await?;
    let mount = format!("{name}:{}", runner::executor::COVERAGE_DIR);
    runner::docker::run(&[
        "run",
        "--rm",
        "--entrypoint",
        "chmod",
        "--volume",
        &mount,
        &coverage_image(reference),
        "0777",
        runner::executor::COVERAGE_DIR,
    ])
    .await?;
    println!("created {name}");
    Ok(())
}

async fn report(reference: &Reference, args: &ReportArgs) -> anyhow::Result<()> {
    std::fs::create_dir_all(&args.out)?;
    let out = std::path::absolute(&args.out)?;
    let source = std::path::absolute(args.source.join("src/main/java"))?;
    anyhow::ensure!(source.is_dir(), "{} is not a directory", source.display());
    let owner = std::fs::metadata(&out)?;
    let user = format!("{}:{}", owner.uid(), owner.gid());
    let exec = format!("{}/{EXEC_FILE}", runner::executor::COVERAGE_DIR);
    let mounts = [
        format!("{}:{}:ro", args.volume, runner::executor::COVERAGE_DIR),
        format!("{}:/out", out.display()),
        format!("{}:/src:ro", source.display()),
    ];
    // Only mongot's own classes: the deploy jar also holds its dependencies, among them
    // multi-release copies of the same class, which JaCoCo refuses to analyze twice.
    let script = format!(
        "mkdir -p /tmp/classes && cd /tmp/classes && {JAR} xf {IMAGE_JAR} {CLASSES} && \
         {JAVA} -jar {CLI} report {exec} --classfiles /tmp/classes/{CLASSES} --sourcefiles /src \
         --csv /out/coverage.csv --xml /out/coverage.xml --html /out/html"
    );
    let mut docker = vec!["run", "--rm", "--user", &user, "--entrypoint", "sh"];
    for mount in &mounts {
        docker.extend(["--volume", mount]);
    }
    let image = coverage_image(reference);
    docker.extend(["--env", "JAVA_TOOL_OPTIONS=", &image, "-c", &script]);
    runner::docker::run_bytes(&docker, std::time::Duration::from_secs(1800)).await?;
    let csv = std::fs::read_to_string(out.join("coverage.csv"))?;
    let summary = summary(&csv)?;
    std::fs::write(out.join("summary.md"), &summary)?;
    println!("{summary}");
    Ok(())
}

/// Branch and line counts of one class or package.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Counts {
    branches_missed: u64,
    branches_covered: u64,
    lines_missed: u64,
    lines_covered: u64,
}

impl Counts {
    fn add(&mut self, other: Counts) {
        self.branches_missed += other.branches_missed;
        self.branches_covered += other.branches_covered;
        self.lines_missed += other.lines_missed;
        self.lines_covered += other.lines_covered;
    }
}

/// A Markdown summary of JaCoCo's CSV report: totals per measured package, then every class
/// with a missed branch, most missed first.
fn summary(csv: &str) -> anyhow::Result<String> {
    let mut packages: BTreeMap<&str, Counts> = BTreeMap::new();
    let mut classes: Vec<(String, Counts)> = Vec::new();
    for line in csv.lines().skip(1) {
        let fields: Vec<&str> = line.split(',').collect();
        let [
            _,
            package,
            class,
            _,
            _,
            branches_missed,
            branches_covered,
            lines_missed,
            lines_covered,
            ..,
        ] = fields.as_slice()
        else {
            anyhow::bail!("unexpected CSV line: {line}");
        };
        let Some(root) = PACKAGES.iter().find(|root| {
            package
                .strip_prefix(**root)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        }) else {
            continue;
        };
        let counts = Counts {
            branches_missed: branches_missed.parse()?,
            branches_covered: branches_covered.parse()?,
            lines_missed: lines_missed.parse()?,
            lines_covered: lines_covered.parse()?,
        };
        packages.entry(root).or_default().add(counts);
        if counts.branches_missed > 0 {
            classes.push((format!("{package}.{class}"), counts));
        }
    }
    classes.sort_by(|a, b| {
        b.1.branches_missed
            .cmp(&a.1.branches_missed)
            .then(a.0.cmp(&b.0))
    });
    let mut text = String::from(
        "| Package | Branches covered | Branches missed | Lines covered | Lines missed |\n| --- | --- | --- | --- | --- |\n",
    );
    for (package, c) in &packages {
        text.push_str(&format!(
            "| `{package}` | {} | {} | {} | {} |\n",
            c.branches_covered, c.branches_missed, c.lines_covered, c.lines_missed
        ));
    }
    text.push_str("\n| Class | Branches missed | Branches covered |\n| --- | --- | --- |\n");
    for (class, c) in &classes {
        text.push_str(&format!(
            "| `{class}` | {} | {} |\n",
            c.branches_missed, c.branches_covered
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_counts_only_the_measured_packages() {
        let csv = "\
GROUP,PACKAGE,CLASS,INSTRUCTION_MISSED,INSTRUCTION_COVERED,BRANCH_MISSED,BRANCH_COVERED,LINE_MISSED,LINE_COVERED,COMPLEXITY_MISSED,COMPLEXITY_COVERED,METHOD_MISSED,METHOD_COVERED
g,com.xgen.mongot.server.grpc,Server,1,2,3,4,5,6,0,0,0,0
g,com.xgen.mongot.server,Main,1,2,0,2,1,1,0,0,0,0
g,com.xgen.mongot.serverless,Other,1,2,9,9,9,9,0,0,0,0
g,com.xgen.mongot.index.lucene.query,Q,1,2,1,0,1,0,0,0,0,0
";
        let text = summary(csv).unwrap();
        assert!(text.contains("| `com.xgen.mongot.server` | 6 | 3 | 7 | 6 |"));
        assert!(text.contains("| `com.xgen.mongot.index.lucene.query` | 0 | 1 | 0 | 1 |"));
        assert!(!text.contains("serverless"));
        assert!(text.contains("| `com.xgen.mongot.server.grpc.Server` | 3 | 4 |"));
        assert!(!text.contains("Main`"));
    }
}
