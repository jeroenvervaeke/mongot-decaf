//! Fixtures: prepared mongot data directories that `replaceDataDir` restores.
//!
//! `fixtures/<name>.yaml` is the recipe, a scenario without expectations. `runner fixture`
//! runs it, stops mongot and packs the data volume and an export of the
//! `__mdb_internal_search` collections into `fixtures/<name>.tar.zst`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use bson::{Bson, Document};
use serde::Deserialize;

use crate::scenario::{Scenario, Setup, Step};

/// The database mongot keeps its catalog in, exported with the data volume.
pub const CATALOG_DB: &str = "__mdb_internal_search";

/// The zstd level fixtures are packed with. They are checked in, so size wins over speed.
const LEVEL: i32 = 19;
const DATA_ENTRY: &str = "data.tar";
const CATALOG_DIR: &str = "catalog/";

/// A packed fixture: the data volume and the catalog collections.
#[derive(Debug, Clone, PartialEq)]
pub struct Fixture {
    /// The data volume as a tar archive, paths relative to the data directory.
    pub data: Vec<u8>,
    /// The documents of each catalog collection, by collection name.
    pub catalog: BTreeMap<String, Vec<Document>>,
}

/// A fixture recipe: `fixtures/<name>.yaml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Recipe {
    /// The image and digest the checked-in archive was made with.
    pub produced_by: String,
    #[serde(default)]
    pub setup: Setup,
    pub steps: Vec<Step>,
}

/// A fixture recipe that cannot be read.
#[derive(Debug, thiserror::Error)]
pub enum RecipeError {
    #[error("cannot read {0}: {1}")]
    Read(PathBuf, std::io::Error),
    #[error("{0} is not a fixture recipe: {1}")]
    Parse(PathBuf, serde_norway::Error),
}

/// A fixture archive that cannot be written.
#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("cannot build the archive: {0}")]
    Io(#[from] std::io::Error),
    #[error("cannot write the catalog as JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// A fixture archive that cannot be read.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("cannot read the archive: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0} is not JSON: {1}")]
    Json(String, serde_json::Error),
    #[error("{0} is not an array of extended JSON documents")]
    NotDocuments(String),
    #[error("the archive has no {DATA_ENTRY}")]
    NoData,
    #[error("unexpected entry {0}")]
    Unexpected(String),
}

/// The recipe of fixture `name` in `fixtures_dir`.
pub fn recipe_path(fixtures_dir: &Path, name: &str) -> PathBuf {
    fixtures_dir.join(format!("{name}.yaml"))
}

/// The archive of fixture `name` in `fixtures_dir`.
pub fn archive_path(fixtures_dir: &Path, name: &str) -> PathBuf {
    fixtures_dir.join(format!("{name}.tar.zst"))
}

impl Recipe {
    pub fn load(path: &Path) -> Result<Self, RecipeError> {
        let text =
            std::fs::read_to_string(path).map_err(|e| RecipeError::Read(path.to_owned(), e))?;
        serde_norway::from_str(&text).map_err(|e| RecipeError::Parse(path.to_owned(), e))
    }

    /// The recipe as a scenario to run.
    pub fn into_scenario(self, name: &str) -> Scenario {
        Scenario {
            id: format!("fixture.{name}"),
            title: format!("produces fixture {name}"),
            source: Vec::new(),
            tags: Vec::new(),
            setup: self.setup,
            steps: self.steps,
            note: None,
        }
    }
}

impl Fixture {
    /// The fixture as a zstd-compressed tar archive.
    pub fn encode(&self) -> Result<Vec<u8>, EncodeError> {
        let mut builder = tar::Builder::new(Vec::new());
        append(&mut builder, DATA_ENTRY, &self.data)?;
        for (collection, docs) in &self.catalog {
            let json: Vec<serde_json::Value> = docs
                .iter()
                .map(|d| Bson::Document(d.clone()).into_canonical_extjson())
                .collect();
            let text = serde_json::to_vec_pretty(&json)?;
            append(
                &mut builder,
                &format!("{CATALOG_DIR}{collection}.json"),
                &text,
            )?;
        }
        let archive = builder.into_inner()?;
        Ok(zstd::encode_all(archive.as_slice(), LEVEL)?)
    }

    /// Reads an archive made by [`Fixture::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let archive = zstd::decode_all(bytes)?;
        let mut data = None;
        let mut catalog = BTreeMap::new();
        for entry in tar::Archive::new(archive.as_slice()).entries()? {
            let mut entry = entry?;
            let path = entry.path()?.to_string_lossy().into_owned();
            let mut content = Vec::new();
            entry.read_to_end(&mut content)?;
            if path == DATA_ENTRY {
                data = Some(content);
            } else if let Some(collection) = path
                .strip_prefix(CATALOG_DIR)
                .and_then(|p| p.strip_suffix(".json"))
            {
                catalog.insert(collection.to_owned(), documents(&path, &content)?);
            } else {
                return Err(DecodeError::Unexpected(path));
            }
        }
        Ok(Self {
            data: data.ok_or(DecodeError::NoData)?,
            catalog,
        })
    }
}

fn append(
    builder: &mut tar::Builder<Vec<u8>>,
    path: &str,
    content: &[u8],
) -> Result<(), std::io::Error> {
    let mut header = tar::Header::new_gnu();
    header.set_size(u64::try_from(content.len()).map_err(std::io::Error::other)?);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, path, content)
}

fn documents(path: &str, content: &[u8]) -> Result<Vec<Document>, DecodeError> {
    let json: Vec<serde_json::Value> =
        serde_json::from_slice(content).map_err(|e| DecodeError::Json(path.to_owned(), e))?;
    json.into_iter()
        .map(|value| match Bson::try_from(value) {
            Ok(Bson::Document(doc)) => Ok(doc),
            Ok(_) | Err(_) => Err(DecodeError::NotDocuments(path.to_owned())),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use bson::{doc, oid::ObjectId};

    use super::*;

    #[test]
    fn decode_reads_what_encode_wrote() {
        let fixture = Fixture {
            data: b"not really a tar".to_vec(),
            catalog: BTreeMap::from([(
                "indexCatalog".to_owned(),
                vec![doc! {
                    "_id": ObjectId::parse_str("5f0000000000000000000001").unwrap(),
                    "uuid": bson::Binary { subtype: bson::spec::BinarySubtype::Uuid, bytes: vec![7; 16] },
                    "n": 1_i64,
                }],
            )]),
        };
        let bytes = fixture.encode().unwrap();
        assert_eq!(Fixture::decode(&bytes).unwrap(), fixture);
    }

    #[test]
    fn decode_rejects_an_archive_without_data() {
        let mut builder = tar::Builder::new(Vec::new());
        append(&mut builder, "catalog/a.json", b"[]").unwrap();
        let bytes = zstd::encode_all(builder.into_inner().unwrap().as_slice(), 1).unwrap();
        assert!(matches!(Fixture::decode(&bytes), Err(DecodeError::NoData)));
    }
}
