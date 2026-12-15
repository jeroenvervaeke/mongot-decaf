use std::process::ExitCode;

use clap::Args;
use runner::executor::Outcome;
use runner::goldens::ScenarioGoldens;
use runner::scenario::Tag;
use runner::suite::{Selected, Suite, select};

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
    let resolved = common.resolve()?;
    let selected = select(&common.scenarios_dir(), &resolved.selection)?;
    let mut suite = Suite::start(
        &common.run_prefix(),
        &resolved.mongod_image,
        &resolved.mongot_image,
        &common.conformance,
        common.timeout_factor,
        common.on_failure(),
    )
    .await?;
    let mut problems = 0_usize;
    for item in selected {
        let Selected::Run(scenario) = item else {
            continue;
        };
        if !scenario.has_tag(Tag::Golden) {
            continue;
        }
        let first = suite.record(&scenario).await;
        let second = suite.record(&scenario).await;
        match (first.outcome, second.outcome) {
            (Outcome::Passed, Outcome::Passed) => {}
            (Outcome::Failed(f), _) | (_, Outcome::Failed(f)) => {
                println!("FAIL {}\n  {}", scenario.id, indent(&f.to_string()));
                problems += 1;
                continue;
            }
        }
        let differences = differences(&first.goldens, &second.goldens);
        if differences.is_empty() {
            suite.write_goldens(&scenario.id, &first.goldens)?;
            println!(
                "RECORDED {} ({} values)",
                scenario.id,
                first.goldens.values().map(|v| v.len()).sum::<usize>()
            );
        } else {
            println!(
                "NONDETERMINISTIC {}\n  {}",
                scenario.id,
                differences.join("\n  ")
            );
            problems += 1;
        }
    }
    suite.stop().await?;
    Ok(if problems == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Golden paths whose values differ between two runs.
fn differences(a: &ScenarioGoldens, b: &ScenarioGoldens) -> Vec<String> {
    let steps: std::collections::BTreeSet<usize> = a.keys().chain(b.keys()).copied().collect();
    let mut out = Vec::new();
    for step in steps {
        let (va, vb) = (a.get(&step), b.get(&step));
        let paths: std::collections::BTreeSet<&String> = va
            .into_iter()
            .flat_map(|v| v.keys())
            .chain(vb.into_iter().flat_map(|v| v.keys()))
            .collect();
        for path in paths {
            let x = va.and_then(|v| v.get(path));
            let y = vb.and_then(|v| v.get(path));
            if x != y {
                out.push(format!("step {step} {path}: {x:?} vs {y:?}"));
            }
        }
    }
    out
}
