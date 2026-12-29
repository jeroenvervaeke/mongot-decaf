//! `--internalTestOverrides`: the feature flag values of the conformance suite. With it, the
//! health server also takes `POST /internal/test/health`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

static OVERRIDES: OnceLock<Overrides> = OnceLock::new();

/// The content of the overrides file.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Overrides {
    /// Static flags by name.
    pub feature_flags: BTreeMap<String, bool>,
    pub dynamic_feature_flags: BTreeMap<String, bool>,
}

/// Reads the file and turns the overrides on for the rest of the process.
pub fn enable(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let overrides = serde_norway::from_str(&std::fs::read_to_string(path)?)?;
    OVERRIDES.get_or_init(|| overrides);
    Ok(())
}

/// The value the overrides give a static feature flag, when they name it.
pub fn feature_flag(name: &str) -> Option<bool> {
    get()?.feature_flags.get(name).copied()
}

/// The value the overrides give a dynamic feature flag, when they name it.
pub fn dynamic_feature_flag(name: &str) -> Option<bool> {
    get()?.dynamic_feature_flags.get(name).copied()
}

/// The overrides, when the process was started with `--internalTestOverrides`.
pub fn get() -> Option<&'static Overrides> {
    OVERRIDES.get()
}
