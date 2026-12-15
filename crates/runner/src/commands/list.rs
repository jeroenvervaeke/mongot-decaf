use std::process::ExitCode;

use runner::suite::{Selected, select};

use super::Common;

pub fn run(common: &Common) -> anyhow::Result<ExitCode> {
    let resolved = common.resolve()?;
    for selected in select(&common.scenarios_dir(), &resolved.selection)? {
        match selected {
            Selected::Run(s) => println!("{}", s.id),
            Selected::Skipped { id, reason } => println!("{id}  (skipped: {reason})"),
        }
    }
    Ok(ExitCode::SUCCESS)
}
