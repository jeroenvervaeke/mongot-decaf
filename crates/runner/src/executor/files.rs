//! `files`: read and write files of the mongot container.

use std::collections::BTreeMap;

use bson::{Bson, Document, doc};

use super::setup::WORLD_READABLE;
use super::{Run, StepFailure};
use crate::config;
use crate::matcher::{GoldenMode, Matcher, Mismatch, Path};
use crate::mongot::{CONFORMANCE_DIR, ConformanceFile, DATA_DIR};
use crate::scenario::{FileWrite, FilesStep};
use crate::template::Template;

impl Run<'_, '_> {
    pub(super) async fn files(&mut self, step: &FilesStep) -> Result<Document, StepFailure> {
        match step {
            FilesStep::ExpectExists(path) => self.expect_exists(path, true).await,
            FilesStep::ExpectAbsent(path) => self.expect_exists(path, false).await,
            FilesStep::ExpectJson { path, json } => self.expect_json(path, json).await,
            FilesStep::ExpectMatch { path, dir, regex } => {
                self.expect_match(path.as_deref(), dir.as_deref(), regex)
                    .await
            }
            FilesStep::PatchJson { path, set } => self.patch_json(path, set).await,
            FilesStep::Write(write) => self.write_file(write).await,
        }
    }

    async fn expect_exists(&self, raw: &str, exists: bool) -> Result<Document, StepFailure> {
        let path = self.volume_path(raw)?;
        let output = self
            .in_volumes(&format!("test -e {}", quote(&path)))
            .await?;
        let found = output.status == Some(0);
        if found != exists {
            let state = if found { "exists" } else { "does not exist" };
            return Err(differs(format!("{path} {state}")));
        }
        Ok(doc! { "exists": found })
    }

    async fn expect_json(&self, raw: &str, expected: &Template) -> Result<Document, StepFailure> {
        let json = self.read_json(raw).await?;
        Matcher::new(&self.captures, GoldenMode::Record)
            .check(expected, Some(&json), &Path::root("json"))
            .map_err(StepFailure::mismatch)?;
        Ok(doc! { "json": json })
    }

    /// `path`: the file's content matches; `dir`: the name of an entry of the directory matches.
    async fn expect_match(
        &self,
        path: Option<&str>,
        dir: Option<&str>,
        pattern: &str,
    ) -> Result<Document, StepFailure> {
        let regex = fancy_regex::Regex::new(pattern)
            .map_err(|e| StepFailure::scenario(format!("regex {pattern}: {e}")))?;
        let (target, text) = match (path, dir) {
            (Some(raw), None) => {
                let path = self.volume_path(raw)?;
                let text = self.read_file(&path).await?;
                if regex.is_match(&text).unwrap_or(false) {
                    return Ok(doc! { "matched": true });
                }
                (path, text)
            }
            (None, Some(raw)) => {
                let dir = self.volume_path(raw)?;
                let output = self.in_volumes(&format!("ls -1 {}", quote(&dir))).await?;
                if output.status != Some(0) {
                    return Err(differs(format!("cannot list {dir}")));
                }
                if let Some(name) = output
                    .stdout
                    .lines()
                    .find(|n| regex.is_match(n).unwrap_or(false))
                {
                    return Ok(doc! { "matched": name });
                }
                (dir, output.stdout)
            }
            _ => {
                return Err(StepFailure::scenario(
                    "expectMatch needs either path or dir",
                ));
            }
        };
        Err(differs(format!(
            "nothing in {target} matches {pattern}:\n{text}"
        )))
    }

    async fn patch_json(
        &self,
        raw: &str,
        set: &BTreeMap<String, Template>,
    ) -> Result<Document, StepFailure> {
        let path = self.volume_path(raw)?;
        let mut json: serde_json::Value = serde_json::from_str(&self.read_file(&path).await?)
            .map_err(|e| differs(format!("{path} is not JSON: {e}")))?;
        for (field, template) in set {
            let value = self
                .document(&Template::Document(vec![(
                    "v".to_owned(),
                    template.clone(),
                )]))?
                .remove("v")
                .unwrap_or(Bson::Null)
                .into_relaxed_extjson();
            set_json_path(&mut json, field, value)
                .ok_or_else(|| StepFailure::scenario(format!("{path} has no field {field}")))?;
        }
        let content = serde_json::to_vec(&json)
            .map_err(|e| StepFailure::infrastructure(format!("{path}: {e}")))?;
        self.write_at(&path, content, WORLD_READABLE).await?;
        Ok(Document::new())
    }

    async fn write_file(&mut self, write: &FileWrite) -> Result<Document, StepFailure> {
        let placeholders = self.placeholders();
        let path = normalize(&placeholders.fill(&write.path)).ok_or_else(|| {
            StepFailure::scenario(format!("not an absolute path: {}", write.path))
        })?;
        let content = match (&write.content, write.from_base_config) {
            (Some(text), false) => placeholders.fill(text).into_bytes(),
            (None, true) => self.derived_config(write)?.into_bytes(),
            _ => {
                return Err(StepFailure::scenario(
                    "files.write needs either content or fromBaseConfig",
                ));
            }
        };
        let mode = match &write.mode {
            Some(m) => u32::from_str_radix(m, 8)
                .map_err(|e| StepFailure::scenario(format!("mode {m}: {e}")))?,
            None => WORLD_READABLE,
        };
        if in_volume(&path) {
            self.write_at(&path, content, mode).await?;
        } else {
            let relative = path.trim_start_matches('/').to_owned();
            self.mongot_mut()?.add_root_file(ConformanceFile {
                path: relative,
                content,
                mode,
            });
        }
        Ok(Document::new())
    }

    /// The base config with `merge` merged over it and `remove` taken out.
    fn derived_config(&self, write: &FileWrite) -> Result<String, StepFailure> {
        let mut value = self.render_config(write.merge.clone())?;
        for path in &write.remove {
            config::remove_path(&mut value, path);
        }
        config::to_yaml(&value).map_err(|e| StepFailure::scenario(format!("config: {e}")))
    }

    async fn read_json(&self, raw: &str) -> Result<Bson, StepFailure> {
        let path = self.volume_path(raw)?;
        let value: serde_json::Value = serde_json::from_str(&self.read_file(&path).await?)
            .map_err(|e| differs(format!("{path} is not JSON: {e}")))?;
        Bson::try_from(value).map_err(|e| differs(format!("{path}: {e}")))
    }

    async fn read_file(&self, path: &str) -> Result<String, StepFailure> {
        let output = self.in_volumes(&format!("cat {}", quote(path))).await?;
        if output.status != Some(0) {
            return Err(differs(format!(
                "cannot read {path}: {}",
                output.stderr.trim()
            )));
        }
        Ok(output.stdout)
    }

    /// Writes a file of the data or `/conformance` volume.
    async fn write_at(&self, path: &str, content: Vec<u8>, mode: u32) -> Result<(), StepFailure> {
        let mongot = self.mongot()?;
        let (relative, written) = if let Some(rest) = strip_dir(path, DATA_DIR) {
            let file = ConformanceFile {
                path: rest.to_owned(),
                content,
                mode,
            };
            (rest, mongot.write_data_files(&[file]).await)
        } else if let Some(rest) = strip_dir(path, CONFORMANCE_DIR) {
            let file = ConformanceFile {
                path: rest.to_owned(),
                content,
                mode,
            };
            (rest, mongot.write_conformance_files(&[file]).await)
        } else {
            return Err(StepFailure::scenario(format!(
                "{path} is outside {DATA_DIR} and {CONFORMANCE_DIR}"
            )));
        };
        written.map_err(|e| StepFailure::infrastructure(format!("write {relative}: {e}")))
    }

    async fn in_volumes(&self, script: &str) -> Result<crate::docker::Output, StepFailure> {
        self.mongot()?
            .inspect_volumes(script)
            .await
            .map_err(|e| StepFailure::infrastructure(e.to_string()))
    }

    /// A path in the data or `/conformance` volume, the only places files steps can read.
    fn volume_path(&self, raw: &str) -> Result<String, StepFailure> {
        let path = normalize(&self.placeholders().fill(raw))
            .ok_or_else(|| StepFailure::scenario(format!("not an absolute path: {raw}")))?;
        if in_volume(&path) {
            Ok(path)
        } else {
            Err(StepFailure::scenario(format!(
                "{path} is outside {DATA_DIR} and {CONFORMANCE_DIR}"
            )))
        }
    }
}

/// A file that is not what the step expects.
fn differs(reason: String) -> StepFailure {
    StepFailure::mismatch(Mismatch {
        path: "files".to_owned(),
        reason,
        actual: None,
    })
}

fn in_volume(path: &str) -> bool {
    strip_dir(path, DATA_DIR).is_some()
        || strip_dir(path, CONFORMANCE_DIR).is_some()
        || path == DATA_DIR
        || path == CONFORMANCE_DIR
}

/// The rest of `path` below `dir`, without the separator.
fn strip_dir<'p>(path: &'p str, dir: &str) -> Option<&'p str> {
    path.strip_prefix(dir)?.strip_prefix('/')
}

/// An absolute path with `.` and `..` resolved; `None` for a relative path.
fn normalize(path: &str) -> Option<String> {
    let rest = path.strip_prefix('/')?;
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

/// Single-quotes a path for `sh`.
fn quote(path: &str) -> String {
    format!("'{}'", path.replace('\'', r"'\''"))
}

/// Sets a dotted path such as `liveIndexes.0.definition.analyzer`; `None` when a parent is
/// missing.
fn set_json_path(root: &mut serde_json::Value, path: &str, value: serde_json::Value) -> Option<()> {
    let (parents, last) = match path.rsplit_once('.') {
        Some((parents, last)) => (Some(parents), last),
        None => (None, path),
    };
    let mut node = root;
    for key in parents.into_iter().flat_map(|p| p.split('.')) {
        node = match node {
            serde_json::Value::Object(map) => map.get_mut(key)?,
            serde_json::Value::Array(items) => items.get_mut(key.parse::<usize>().ok()?)?,
            serde_json::Value::Null
            | serde_json::Value::Bool(_)
            | serde_json::Value::Number(_)
            | serde_json::Value::String(_) => return None,
        };
    }
    match node {
        serde_json::Value::Object(map) => {
            map.insert(last.to_owned(), value);
        }
        serde_json::Value::Array(items) => {
            *items.get_mut(last.parse::<usize>().ok()?)? = value;
        }
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => return None,
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("/data/mongot/../plainfile", Some("/data/plainfile"))]
    #[case("/data/mongot/./x//y", Some("/data/mongot/x/y"))]
    #[case("/..", Some("/"))]
    #[case("data/mongot", None)]
    fn normalizes_absolute_paths(#[case] path: &str, #[case] expected: Option<&str>) {
        assert_eq!(normalize(path).as_deref(), expected);
    }

    #[test]
    fn sets_a_field_inside_an_array() {
        let mut json =
            serde_json::json!({ "liveIndexes": [ { "definition": { "analyzer": "a" } } ] });
        set_json_path(&mut json, "liveIndexes.0.definition.analyzer", "b".into()).unwrap();
        assert_eq!(json["liveIndexes"][0]["definition"]["analyzer"], "b");
    }

    #[test]
    fn a_missing_parent_is_none() {
        let mut json = serde_json::json!({ "a": {} });
        assert_eq!(set_json_path(&mut json, "b.c", 1.into()), None);
    }

    #[test]
    fn quotes_single_quotes_for_sh() {
        assert_eq!(quote("/a'b"), r"'/a'\''b'");
    }
}
