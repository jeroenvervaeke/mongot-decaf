use std::path::{Path, PathBuf};

use super::ScenarioFile;
use crate::template::{MergeError, apply_merge_keys};

/// A scenario file that cannot be read or parsed.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} is not valid YAML: {source}")]
    Yaml {
        path: PathBuf,
        source: serde_norway::Error,
    },
    #[error("{path}: {source}")]
    Merge { path: PathBuf, source: MergeError },
    #[error("{path}: {source}")]
    Model {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{path}: {} invalid scenarios:\n{}", .errors.len(), .errors.iter().map(|(id, e)| format!("  {id}: {e}")).collect::<Vec<_>>().join("\n"))]
    Scenarios {
        path: PathBuf,
        errors: Vec<(String, serde_json::Error)>,
    },
}

/// Reads and parses one scenario file.
pub fn load_file(path: &Path) -> Result<ScenarioFile, LoadError> {
    let text = std::fs::read_to_string(path).map_err(|source| LoadError::Read {
        path: path.to_owned(),
        source,
    })?;
    let value: serde_norway::Value =
        serde_norway::from_str(&text).map_err(|source| LoadError::Yaml {
            path: path.to_owned(),
            source,
        })?;
    let value = apply_merge_keys(value).map_err(|source| LoadError::Merge {
        path: path.to_owned(),
        source,
    })?;
    let json = serde_json::to_value(value).map_err(|source| LoadError::Model {
        path: path.to_owned(),
        source,
    })?;
    let raw: RawFile = serde_json::from_value(json).map_err(|source| LoadError::Model {
        path: path.to_owned(),
        source,
    })?;
    let mut scenarios = Vec::new();
    let mut errors = Vec::new();
    for value in raw.scenarios {
        let id = value
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("<no id>")
            .to_owned();
        match serde_json::from_value(value) {
            Ok(scenario) => scenarios.push(scenario),
            Err(e) => errors.push((id, e)),
        }
    }
    if !errors.is_empty() {
        return Err(LoadError::Scenarios {
            path: path.to_owned(),
            errors,
        });
    }
    Ok(ScenarioFile {
        area: raw.area,
        description: raw.description,
        scenarios,
    })
}

/// A scenario file whose scenarios are parsed one by one, so every invalid one is reported.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    area: String,
    description: String,
    scenarios: Vec<serde_json::Value>,
}

/// Reads every `*.yaml` file of a directory, in file name order.
pub fn load_dir(dir: &Path) -> Result<Vec<(PathBuf, ScenarioFile)>, LoadError> {
    let entries = std::fs::read_dir(dir).map_err(|source| LoadError::Read {
        path: dir.to_owned(),
        source,
    })?;
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|source| LoadError::Read {
                path: dir.to_owned(),
                source,
            })?
            .path();
        if path.extension().is_some_and(|e| e == "yaml") {
            paths.push(path);
        }
    }
    paths.sort();
    paths
        .into_iter()
        .map(|p| load_file(&p).map(|f| (p, f)))
        .collect()
}
