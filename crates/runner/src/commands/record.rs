use std::collections::BTreeSet;
use std::process::ExitCode;

use clap::Args;
use runner::executor::Outcome;
use runner::goldens::{self, ScenarioGoldens};
use runner::pool::{self, Mode, OnFailure, Report};
use runner::scenario::Tag;

use super::Common;
use super::check::indent;

#[derive(Debug, Args)]
pub struct RecordArgs {
    #[command(flatten)]
    common: Common,
}

/// Runs every selected scenario that uses `$$golden` twice, each time with a fresh data
/// directory, and writes the goldens when both runs pass and saw the same values.
pub async fn run(args: RecordArgs) -> anyhow::Result<ExitCode> {
    let common = &args.common;
    let mut prepared = common.prepare().await?;
    prepared.scenarios.retain(|s| s.has_tag(Tag::Golden));
    println!(
        "recording {} scenarios with {} jobs",
        prepared.scenarios.len(),
        common.jobs
    );
    let goldens_dir = common.conformance.join("goldens");
    let mut running = pool::run(
        &prepared.config,
        common.jobs,
        prepared.scenarios,
        Mode::Record,
        OnFailure::Continue,
    );
    let mut problems = Vec::new();
    while let Some(report) = running.reports.recv().await {
        let Report::Recorded { first, second } = report else {
            continue;
        };
        let id = first.id.clone();
        match (first.outcome, second.outcome) {
            (Outcome::Passed, Outcome::Passed) => {}
            (Outcome::Failed(f), _) | (_, Outcome::Failed(f)) => {
                println!("FAIL {id}\n  {}", indent(&f.to_string()));
                problems.push(id);
                continue;
            }
        }
        let differences = differences(&first.goldens, &second.goldens);
        if differences.is_empty() {
            goldens::write(&goldens_dir, &id, &first.goldens)?;
            let values: usize = first.goldens.values().map(|v| v.len()).sum();
            println!("RECORDED {id} ({values} values)");
        } else {
            println!("NONDETERMINISTIC {id}\n  {}", differences.join("\n  "));
            problems.push(id);
        }
    }
    running.finish().await?;
    problems.sort();
    for id in &problems {
        println!("  not recorded: {id}");
    }
    Ok(if problems.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Golden paths whose values differ between two runs.
fn differences(a: &ScenarioGoldens, b: &ScenarioGoldens) -> Vec<String> {
    let steps: BTreeSet<usize> = a.keys().chain(b.keys()).copied().collect();
    let mut out = Vec::new();
    for step in steps {
        let (va, vb) = (a.get(&step), b.get(&step));
        let paths: BTreeSet<&String> = va
            .into_iter()
            .flat_map(|v| v.keys())
            .chain(vb.into_iter().flat_map(|v| v.keys()))
            .collect();
        for path in paths {
            let (x, y) = (va.and_then(|v| v.get(path)), vb.and_then(|v| v.get(path)));
            if x != y {
                out.push(format!("step {step} {path}: {x:?} vs {y:?}"));
            }
        }
    }
    out
}
