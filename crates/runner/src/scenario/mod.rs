//! The typed model of a scenario file, as `scenario-format.md` defines it.

mod load;
mod setup;
mod step;

use serde::Deserialize;

pub use crate::namespace::Namespace;
pub use load::{LoadError, load_dir, load_file};
pub use setup::*;
pub use step::*;

/// One `NN-<area>.yaml` file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioFile {
    pub area: String,
    pub description: String,
    pub scenarios: Vec<Scenario>,
}

/// One scenario: a setup and steps run in order.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub source: Vec<String>,
    #[serde(default)]
    pub tags: Vec<Tag>,
    #[serde(default)]
    pub setup: Setup,
    pub steps: Vec<Step>,
    pub note: Option<String>,
}

/// The tags of the format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
#[value(rename_all = "kebab-case")]
pub enum Tag {
    Protocol,
    Error,
    Replication,
    Fault,
    Restart,
    Golden,
    Slow,
    Analysis,
    NeedsHook,
    Upgrade,
    Quarantine,
}

impl Scenario {
    pub fn has_tag(&self, tag: Tag) -> bool {
        self.tags.contains(&tag)
    }
}
