//! Golden files: `goldens/<scenario-id>.json`, values recorded from the Java mongot by step.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bson::Bson;

use crate::matcher::GoldenValues;

/// The golden values of one scenario, by step index.
pub type ScenarioGoldens = BTreeMap<usize, GoldenValues>;

/// A golden file that cannot be read or written.
#[derive(Debug, thiserror::Error)]
pub enum GoldenError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}: {source}")]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{path}: `{key}` is not a step index")]
    StepKey { path: PathBuf, key: String },
    #[error("{path}: value at {key} is not Extended JSON: {message}")]
    Value {
        path: PathBuf,
        key: String,
        message: String,
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
struct File {
    steps: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

/// The golden file of a scenario.
pub fn path(dir: &Path, scenario_id: &str) -> PathBuf {
    dir.join(format!("{scenario_id}.json"))
}

/// Reads a scenario's goldens; a missing file means no goldens.
pub fn read(dir: &Path, scenario_id: &str) -> Result<ScenarioGoldens, GoldenError> {
    let path = path(dir, scenario_id);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ScenarioGoldens::new()),
        Err(source) => return Err(GoldenError::Io { path, source }),
    };
    let file: File = serde_json::from_str(&text).map_err(|source| GoldenError::Json {
        path: path.clone(),
        source,
    })?;
    file.steps
        .into_iter()
        .map(|(step, values)| {
            let index = step
                .parse::<usize>()
                .map_err(|_parse| GoldenError::StepKey {
                    path: path.clone(),
                    key: step.clone(),
                })?;
            let values = values
                .into_iter()
                .map(|(key, value)| {
                    let bson = Bson::try_from(value).map_err(|e| GoldenError::Value {
                        path: path.clone(),
                        key: key.clone(),
                        message: e.to_string(),
                    })?;
                    Ok((key, bson))
                })
                .collect::<Result<GoldenValues, GoldenError>>()?;
            Ok((index, values))
        })
        .collect()
}

/// Writes a scenario's goldens in canonical Extended JSON, or removes the file when there are none.
pub fn write(dir: &Path, scenario_id: &str, goldens: &ScenarioGoldens) -> Result<(), GoldenError> {
    let path = path(dir, scenario_id);
    if goldens.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(GoldenError::Io { path, source: e })
            }
            _ => Ok(()),
        };
    }
    let file = File {
        steps: goldens
            .iter()
            .map(|(step, values)| {
                let values = values
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone().into_canonical_extjson()))
                    .collect();
                (step.to_string(), values)
            })
            .collect(),
    };
    let mut text = serde_json::to_string_pretty(&file).map_err(|source| GoldenError::Json {
        path: path.clone(),
        source,
    })?;
    text.push('\n');
    std::fs::create_dir_all(dir).map_err(|source| GoldenError::Io {
        path: dir.to_owned(),
        source,
    })?;
    std::fs::write(&path, text).map_err(|source| GoldenError::Io { path, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_canonical_extended_json_by_step() {
        let dir = std::env::temp_dir().join(format!("goldens-test-{}", std::process::id()));
        let goldens = ScenarioGoldens::from([(
            4,
            GoldenValues::from([(
                "reply.cursor.nextBatch[_id=1].$searchScore".to_owned(),
                Bson::Double(2.5),
            )]),
        )]);
        write(&dir, "s", &goldens).unwrap();
        let text = std::fs::read_to_string(path(&dir, "s")).unwrap();
        assert_eq!(
            text,
            "{\n  \"steps\": {\n    \"4\": {\n      \"reply.cursor.nextBatch[_id=1].$searchScore\": {\n        \"$numberDouble\": \"2.5\"\n      }\n    }\n  }\n}\n"
        );
        assert_eq!(read(&dir, "s").unwrap(), goldens);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
