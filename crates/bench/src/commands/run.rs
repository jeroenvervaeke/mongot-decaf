use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, bail};
use bench::compare::{self, Sides};
use bench::datasets::Datasets;
use bench::environment::BenchEnv;
use bench::prepare;
use bench::report::{self, Mode};
use bench::session::{Container, Session};
use bench::workload::{DatasetRef, IndexSource};
use clap::Args;
use runner::reference::Reference;

use super::{Paths, StateArgs};

#[derive(Debug, Args)]
pub struct RunArgs {
    #[command(flatten)]
    paths: Paths,
    #[command(flatten)]
    state: StateArgs,
    /// Workload ids to run; all workloads when none are given.
    #[arg(long = "workload")]
    ids: Vec<String>,
    /// The reference image; defaults to session.yaml's images.reference.
    #[arg(long)]
    a: Option<String>,
    /// The candidate image; defaults to session.yaml's images.candidate.
    #[arg(long)]
    b: Option<String>,
    /// Run the reference as both A and B, and judge with the A/A rule.
    #[arg(long)]
    aa: bool,
    /// Pairs of rounds; defaults to each workload's `rounds`.
    #[arg(long)]
    pairs: Option<u32>,
    /// Where rounds and the report are written.
    #[arg(long, default_value = "target/bench-out")]
    out: PathBuf,
    /// The mongod version from conformance/reference.yaml; defaults to session.yaml's.
    #[arg(long)]
    mongod_version: Option<String>,
    /// Container and network name prefix.
    #[arg(long, default_value = "bench")]
    prefix: String,
    /// Run every container on this machine's docker daemon, ignoring session.yaml's hosts.
    #[arg(long)]
    local: bool,
    /// docker --cpus for mongot instead of session.yaml's.
    #[arg(long)]
    mongot_cpus: Option<f64>,
    /// docker --memory for mongot instead of session.yaml's.
    #[arg(long)]
    mongot_memory: Option<String>,
    /// At most this many source rows per config of a Hugging Face dataset, for small machines.
    /// Such a run is a smoke test, not a comparison on the agreed data.
    #[arg(long)]
    max_rows: Option<u64>,
}

pub async fn run(args: RunArgs) -> anyhow::Result<ExitCode> {
    let session_path = args.paths.benchmarks.join("session.yaml");
    let session = if args.local {
        Session::load_unchecked(&session_path)?
    } else {
        Session::load(&session_path)?
    };
    if !args.local {
        bail!(
            "remote sessions over SSH are not supported by this harness yet; run with --local on \
             one host"
        );
    }
    let reference = Reference::load(&args.paths.conformance.join("reference.yaml"))?;
    let version = args
        .mongod_version
        .clone()
        .unwrap_or_else(|| session.mongod.version.clone());
    let mongod_image = reference
        .mongod(&version)
        .with_context(|| format!("mongod version {version}"))?;
    let image_a = args
        .a
        .clone()
        .unwrap_or_else(|| session.images.reference.clone());
    let image_b = if args.aa {
        image_a.clone()
    } else {
        args.b
            .clone()
            .unwrap_or_else(|| session.images.candidate.clone())
    };
    if image_b == "FILL" || image_a == "FILL" {
        bail!("give --a and --b, or fill images in session.yaml");
    }
    let datasets = Datasets::load(&args.paths.benchmarks.join("datasets.yaml"))?;
    let all = args.paths.load_workloads()?;
    let selected: Vec<_> = all
        .iter()
        .filter(|w| args.ids.is_empty() || args.ids.contains(&w.id))
        .collect();
    if selected.is_empty() {
        bail!("no workload matches {:?}", args.ids);
    }
    runner::memory::check_jobs(1)?;
    let container = Container {
        cpus: args.mongot_cpus.unwrap_or(session.container.cpus),
        memory: args
            .mongot_memory
            .clone()
            .unwrap_or_else(|| session.container.memory.clone()),
    };
    let mut env = BenchEnv::start(
        &args.prefix,
        &mongod_image,
        &args.paths.conformance,
        &container,
    )
    .await
    .context("starting the replica set")?;
    let result = run_workloads(&mut env, &args, &selected, &datasets, (&image_a, &image_b)).await;
    let destroyed = env.destroy().await;
    let reports = result?;
    destroyed?;
    let mode = if args.aa { Mode::AaTest } else { Mode::Compare };
    let header = format!(
        "# Benchmark report\n\nA: `{image_a}`\n\nB: `{image_b}`\n\nmongod: `{mongod_image}`\n\nMode: {mode:?}"
    );
    let text = report::markdown(&reports, &header);
    std::fs::write(args.out.join("report.md"), &text)?;
    prepare::write_json(&args.out.join("report.json"), &reports)?;
    print!("{text}");
    let failed = reports.iter().any(|r| r.gated && (!r.passed || !r.valid));
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

async fn run_workloads(
    env: &mut BenchEnv,
    args: &RunArgs,
    workloads: &[&bench::workload::Workload],
    datasets: &Datasets,
    images: (&str, &str),
) -> anyhow::Result<Vec<report::WorkloadReport>> {
    let mut reports = Vec::new();
    let mode = if args.aa { Mode::AaTest } else { Mode::Compare };
    for workload in workloads {
        let dataset_id = match &workload.dataset {
            DatasetRef::Named(id) | DatasetRef::Generated { id, .. } => id,
        };
        let dataset = datasets
            .datasets
            .get(dataset_id)
            .with_context(|| format!("dataset {dataset_id} is not in datasets.yaml"))?;
        let (base, pools) = match &workload.dataset {
            DatasetRef::Generated { .. } => {
                prepare::generated_dataset(env, &args.state.state, &workload.dataset, dataset).await
            }
            DatasetRef::Named(id) => {
                let file = args.paths.benchmarks.join("datasets.yaml");
                prepare::named_dataset(env, &args.state.state, &file, id, dataset, args.max_rows)
                    .await
            }
        }
        .with_context(|| format!("preparing {dataset_id}"))?;
        let snapshot = |manifest: &prepare::Manifest| manifest.snapshot();
        let sides = match workload.index.from {
            IndexSource::Build => Sides {
                a: (images.0, snapshot(&base)),
                b: (images.1, snapshot(&base)),
            },
            IndexSource::Fixture => {
                let fa = prepare::index_fixture(
                    env,
                    &args.state.state,
                    workload,
                    (&base, &pools, dataset),
                    images.0,
                )
                .await?;
                let fb = prepare::index_fixture(
                    env,
                    &args.state.state,
                    workload,
                    (&base, &pools, dataset),
                    images.1,
                )
                .await?;
                Sides {
                    a: (images.0, snapshot(&fa)),
                    b: (images.1, snapshot(&fb)),
                }
            }
        };
        let truth = bench::ground_truth::ground_truth(
            env,
            &args.state.state,
            workload,
            dataset,
            &base,
            &pools,
            images.0,
        )
        .await
        .context("computing the ground truth for recall")?;
        let pairs = args.pairs.unwrap_or(workload.rounds);
        let (rounds, mismatches) = compare::run_pairs(
            env,
            workload,
            dataset,
            &pools,
            base.documents,
            &sides,
            truth.as_ref(),
            pairs,
            &args.out,
        )
        .await?;
        reports.push(report::workload_report(
            workload,
            &rounds,
            mismatches.len(),
            mode,
        ));
    }
    Ok(reports)
}
