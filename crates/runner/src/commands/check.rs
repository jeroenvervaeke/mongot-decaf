use std::process::ExitCode;
use std::time::Instant;

use clap::Args;
use runner::executor::Outcome;
use runner::pool::{self, Mode, OnFailure, Report};

use super::Common;

#[derive(Debug, Args)]
pub struct CheckArgs {
    #[command(flatten)]
    common: Common,
    /// Stop starting scenarios after the first failure.
    #[arg(long)]
    fail_fast: bool,
}

pub async fn run(args: CheckArgs) -> anyhow::Result<ExitCode> {
    let common = &args.common;
    let prepared = common.prepare().await?;
    println!(
        "mongot {} | mongod {} ({}) | {} selected, {} skipped | {} jobs",
        prepared.config.mongot_image,
        prepared.mongod_version,
        prepared.config.mongod_image,
        prepared.scenarios.len(),
        prepared.skipped,
        common.jobs
    );
    let started = Instant::now();
    let on_failure = if args.fail_fast {
        OnFailure::Stop
    } else {
        OnFailure::Continue
    };
    let mut running = pool::run(
        &prepared.config,
        common.jobs,
        prepared.scenarios,
        Mode::Check,
        on_failure,
    );
    let (mut passed, mut failed) = (0_usize, Vec::new());
    while let Some(report) = running.reports.recv().await {
        let Report::Checked(result) = report else {
            continue;
        };
        let seconds = result.duration.as_secs_f64();
        match result.outcome {
            Outcome::Passed => {
                println!("PASS {} ({seconds:.1}s)", result.id);
                passed += 1;
            }
            Outcome::Failed(failure) => {
                println!(
                    "FAIL {} ({seconds:.1}s)\n  {}",
                    result.id,
                    indent(&failure.to_string())
                );
                failed.push(result.id);
            }
        }
    }
    running.finish().await?;
    failed.sort();
    println!(
        "\n{passed} passed, {} failed, {} skipped in {:.0}s",
        failed.len(),
        prepared.skipped,
        started.elapsed().as_secs_f64()
    );
    for id in &failed {
        println!("  failed: {id}");
    }
    Ok(if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub fn indent(text: &str) -> String {
    text.replace('\n', "\n  ")
}
