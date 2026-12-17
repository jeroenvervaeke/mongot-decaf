mod run;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use bench::environment::SNAPSHOT_LABEL;
use bench::report::{self, Mode};
use bench::results::RoundResult;
use bench::workload;
use clap::{Args, Parser, Subcommand};
use runner::docker;

/// Compares two mongot images on the benchmark workloads.
#[derive(Debug, Parser)]
#[command(name = "bench", version)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run workloads on both images in alternating pairs of rounds and report the comparison.
    Run(Box<run::RunArgs>),
    /// Report the rounds already written to an output directory.
    Report(ReportArgs),
    /// Remove every snapshot volume and the state directory.
    Clean(StateArgs),
}

/// Where the inputs of a session are.
#[derive(Debug, Args)]
pub struct Paths {
    /// The benchmarks directory: workloads/, datasets.yaml and session.yaml.
    #[arg(long, default_value = "benchmarks")]
    benchmarks: PathBuf,
    /// The conformance directory, for base-config.yaml and reference.yaml.
    #[arg(long, default_value = "conformance")]
    conformance: PathBuf,
    /// Workload files to read instead of benchmarks/workloads.
    #[arg(long)]
    workloads: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct StateArgs {
    /// Where snapshot manifests and generator pools are kept.
    #[arg(long, default_value = "target/bench-state")]
    state: PathBuf,
}

#[derive(Debug, Args)]
struct ReportArgs {
    #[command(flatten)]
    paths: Paths,
    /// The output directory of a run.
    #[arg(long)]
    out: PathBuf,
    /// Judge as an A/A test: every interval within half its limit.
    #[arg(long)]
    aa: bool,
}

pub async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    match cli.command {
        Command::Run(args) => run::run(*args).await,
        Command::Report(args) => report(&args),
        Command::Clean(args) => clean(&args).await,
    }
}

impl Paths {
    fn load_workloads(&self) -> anyhow::Result<Vec<workload::Workload>> {
        let path = self
            .workloads
            .clone()
            .unwrap_or_else(|| self.benchmarks.join("workloads"));
        Ok(if path.is_dir() {
            workload::load_dir(&path)?
        } else {
            workload::load_file(&path)?
        })
    }
}

fn report(args: &ReportArgs) -> anyhow::Result<ExitCode> {
    let workloads = args.paths.load_workloads()?;
    let mode = if args.aa { Mode::AaTest } else { Mode::Compare };
    let mut reports = Vec::new();
    for workload in &workloads {
        let dir = args.out.join(&workload.id);
        if !dir.is_dir() {
            continue;
        }
        let mut rounds: Vec<RoundResult> = Vec::new();
        for entry in
            std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?
        {
            let path = entry?.path();
            let is_round = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("pair-"));
            if is_round {
                rounds.push(bench::prepare::read_json(&path)?);
            }
        }
        let mismatches: Vec<bench::compare::MismatchReport> =
            bench::prepare::read_json(&dir.join("mismatches.json")).unwrap_or_default();
        reports.push(report::workload_report(
            workload,
            &rounds,
            mismatches.len(),
            mode,
        ));
    }
    let text = report::markdown(&reports, "# Benchmark report");
    std::fs::write(args.out.join("report.md"), &text)?;
    bench::prepare::write_json(&args.out.join("report.json"), &reports)?;
    print!("{text}");
    let failed = reports.iter().any(|r| r.gated && (!r.passed || !r.valid));
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

async fn clean(args: &StateArgs) -> anyhow::Result<ExitCode> {
    let filter = format!("label={SNAPSHOT_LABEL}");
    let volumes = docker::run(&["volume", "ls", "-q", "--filter", &filter]).await?;
    let names: Vec<&str> = volumes.lines().filter(|l| !l.is_empty()).collect();
    if !names.is_empty() {
        let mut command = vec!["volume", "rm"];
        command.extend(&names);
        docker::run(&command).await?;
    }
    if args.state.exists() {
        std::fs::remove_dir_all(&args.state)?;
    }
    println!("removed {} snapshot volumes", names.len());
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::Cli;

    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }
}
