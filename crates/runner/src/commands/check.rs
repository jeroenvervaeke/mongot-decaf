use std::process::ExitCode;
use std::time::Instant;

use clap::Args;
use runner::executor::Outcome;
use runner::suite::{Selected, Suite, select};

use super::Common;

#[derive(Debug, Args)]
pub struct CheckArgs {
    #[command(flatten)]
    common: Common,
    /// Stop at the first failing scenario.
    #[arg(long)]
    fail_fast: bool,
}

pub async fn run(args: CheckArgs) -> anyhow::Result<ExitCode> {
    let common = &args.common;
    let resolved = common.resolve()?;
    let selected = select(&common.scenarios_dir(), &resolved.selection)?;
    println!(
        "mongot {} | mongod {} ({}) | {} scenarios",
        resolved.mongot_image,
        resolved.mongod_version,
        resolved.mongod_image,
        selected.len()
    );
    let started = Instant::now();
    let mut suite = Suite::start(
        &common.run_prefix(),
        &resolved.mongod_image,
        &resolved.mongot_image,
        &common.conformance,
        common.timeout_factor,
        common.on_failure(),
    )
    .await?;
    let (mut passed, mut failed, mut skipped) = (Vec::new(), Vec::new(), 0_usize);
    for item in selected {
        let scenario = match item {
            Selected::Run(s) => s,
            Selected::Skipped { .. } => {
                skipped += 1;
                continue;
            }
        };
        let result = suite.check(&scenario).await?;
        match result.outcome {
            Outcome::Passed => {
                println!("PASS {} ({:.1}s)", result.id, result.duration.as_secs_f64());
                passed.push(result.id);
            }
            Outcome::Failed(failure) => {
                println!(
                    "FAIL {} ({:.1}s)\n  {}",
                    result.id,
                    result.duration.as_secs_f64(),
                    indent(&failure.to_string())
                );
                failed.push(result.id);
                if args.fail_fast {
                    break;
                }
            }
        }
    }
    suite.stop().await?;
    println!(
        "\n{} passed, {} failed, {} skipped in {:.0}s",
        passed.len(),
        failed.len(),
        skipped,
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
