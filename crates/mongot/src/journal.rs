//! The journals in the data directory: `configJournal.json`, the indexes this server had when
//! it last ran, and `dynamicFeatureFlagsJournal.json`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::definition::IndexKind;
use crate::model::CatalogEntry;

const LOGGER: &str = "com.xgen.mongot.config.manager.DefaultConfigManager";
const CONFIG_JOURNAL: &str = "configJournal.json";
const FLAGS_JOURNAL: &str = "dynamicFeatureFlagsJournal.json";
/// `IndexFormatVersion.CURRENT` and `MIN_SUPPORTED_VERSION`.
const CURRENT_FORMAT: i64 = 6;
const MIN_FORMAT: i64 = 5;
/// The dynamic feature flags the community edition turns on.
const DEFAULT_FLAGS: [&str; 4] = [
    "mongot.featureFlag.autoEmbeddingMaterializeVectorSearch",
    "mongot.featureFlag.enableBloomFilterNaturalOrderInitialSync",
    "mongot.featureFlag.enableMvGc",
    "mongot.featureFlag.enableMvGcDeletion",
];

/// Which generation of an index a build is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Role {
    /// It answers queries.
    Live,
    /// It is built to replace the live one.
    Staged,
}

/// A build of an index that a restart goes on with.
#[derive(Debug, Clone, PartialEq)]
pub struct Build {
    pub role: Role,
    /// The number in the name of the store.
    pub number: u32,
    /// The catalog row the build was made from. The catalog may have a newer one.
    pub entry: CatalogEntry,
}

/// `ConfigJournalV1`, as far as this server reads and writes it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigJournal {
    version: i64,
    staged_indexes: Vec<Entry>,
    indexes: Vec<Entry>,
    deleted_indexes: [Value; 0],
    staged_vector_indexes: Vec<Entry>,
    vector_indexes: Vec<Entry>,
    deleted_vector_indexes: [Value; 0],
    /// Not a field of the reference, which ignores it. The definitions above lose their BSON
    /// types; these are the same builds with everything a restart needs.
    builds: Vec<StoredBuild>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredBuild {
    role: Role,
    number: u32,
    /// The catalog row as canonical Extended JSON.
    row: Value,
}

#[derive(Debug, Serialize)]
struct Entry {
    index: Value,
    analyzers: [Value; 0],
    generation: Value,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FeatureFlags {
    dynamic_feature_flags: Vec<FeatureFlag>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FeatureFlag {
    feature_flag_name: String,
    phase: Option<String>,
    #[serde(default)]
    allowed_list: Vec<Value>,
    #[serde(default)]
    blocked_list: Vec<Value>,
    rollout_percentage: Option<i32>,
    scope: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    /// The file is not a version 1 journal. The reason is "failed to read config journal".
    #[error("{0}")]
    Unreadable(String),
    /// An index cannot be loaded. The reason is "failed to initialize from config journal".
    #[error("Index format version is not supported: {0}")]
    Unsupported(i64),
}

/// An index of the last run whose definition does not parse (`IncompatibleIndexes`). It holds
/// readiness until the index is fixed or dropped.
#[derive(Debug, PartialEq)]
pub struct Quarantined {
    pub database: String,
    pub collection_uuid: String,
    pub name: String,
    pub error: String,
}

impl Quarantined {
    fn is_of(&self, entry: &CatalogEntry) -> bool {
        let key = &entry.key;
        self.database == entry.database() && self.collection_uuid == key.collection_uuid.to_string() && self.name == key.index_name
    }
}

/// What `configJournal.json` says of the last run.
#[derive(Debug, Default, PartialEq)]
pub struct LastRun {
    /// The number of indexes, which have to be initialized before the server is healthy.
    pub indexes: usize,
    /// The entries that do not parse.
    pub quarantined: Vec<Quarantined>,
    /// The builds to go on with. A journal that Java wrote names none.
    pub builds: Vec<Build>,
}

/// Reads `configJournal.json`. A missing file is an empty journal.
pub fn read(data_path: &Path) -> Result<LastRun, JournalError> {
    let Ok(text) = std::fs::read_to_string(data_path.join(CONFIG_JOURNAL)) else {
        return Ok(LastRun::default());
    };
    let journal: Value = serde_json::from_str(&text).map_err(|_e| JournalError::Unreadable(format!("Failed to parse:{text}")))?;
    if journal["version"] != 1 {
        let version = "\"version\" must be set to 1 for this config format.";
        return Err(JournalError::Unreadable(version.to_owned()));
    }
    let (mut indexes, mut quarantined) = (0, Vec::new());
    for (list, body) in [("indexes", "mappings"), ("vectorIndexes", "fields")] {
        for entry in journal[list].as_array().into_iter().flatten() {
            let (index, format) = (&entry["index"], entry["generation"]["formatVersion"].as_i64());
            let format = format.unwrap_or(CURRENT_FORMAT);
            if !index[body].is_object() && !index[body].is_array() {
                let text = |key: &str| index[key].as_str().unwrap_or_default().to_owned();
                quarantined.push(Quarantined {
                    database: text("database"),
                    collection_uuid: text("collectionUUID"),
                    name: text("name"),
                    error: format!("\"index.{body}\" must be a {}", if body == "fields" { "array" } else { "document" }),
                });
            } else if format < MIN_FORMAT {
                return Err(JournalError::Unsupported(format));
            } else {
                if format < CURRENT_FORMAT {
                    crate::info!("com.xgen.mongot.config.manager.IndexFormatVersionUpgrader", "Going to upgrade index format version for non-current index", "indexId" => index["indexID"], "formatVersion" => format);
                }
                indexes += 1;
            }
        }
    }
    // A quarantined index is never loaded (`IncompatibleIndexes`), also not from its last build.
    let builds = journal["builds"].as_array().into_iter().flatten().filter_map(restore);
    let builds = builds.filter(|build| !quarantined.iter().any(|index| index.is_of(&build.entry))).collect();
    Ok(LastRun { indexes, quarantined, builds })
}

/// A build that cannot be read is made again.
fn restore(stored: &Value) -> Option<Build> {
    let StoredBuild { role, number, row } = StoredBuild::deserialize(stored).ok()?;
    Some(Build { role, number, entry: bson::deserialize_from_bson(bson::Bson::try_from(row).ok()?).ok()? })
}

/// Writes `configJournal.json`.
pub struct Journal {
    path: PathBuf,
    /// What the file holds, unless an earlier run wrote it.
    written: Mutex<Option<Vec<u8>>>,
}

impl Journal {
    pub fn new(data_path: &Path) -> Self {
        let path = data_path.join(CONFIG_JOURNAL);
        // A server without indexes does not write a journal.
        let written = if path.exists() { None } else { content(&[]).ok() };
        Self { path, written: Mutex::new(written) }
    }

    /// Makes the journal say that the server has these builds, when it does not yet. The file is
    /// replaced as a whole, so a crash leaves the old or the new one.
    pub fn record(&self, builds: &[Build]) -> std::io::Result<()> {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        let content = content(builds)?;
        if written.as_ref() != Some(&content) {
            let replacement = self.path.with_extension("json.new");
            let mut file = std::fs::File::create(&replacement)?;
            file.write_all(&content)?;
            file.sync_all()?;
            std::fs::rename(replacement, &self.path)?;
            *written = Some(content);
        }
        Ok(())
    }
}

fn content(builds: &[Build]) -> std::io::Result<Vec<u8>> {
    let entries = |role: Role, kind: IndexKind| -> Vec<Entry> {
        let is_one = |build: &&Build| {
            let is_vector = build.entry.definition.get_str("type").is_ok_and(|kind| kind == "vectorSearch");
            build.role == role && is_vector == (kind == IndexKind::VectorSearch)
        };
        let entry = |build: &Build| Entry {
            index: lossy_json(&build.entry.definition.clone().into()),
            analyzers: [],
            generation: json!({"userVersion": build.number, "formatVersion": CURRENT_FORMAT}),
        };
        builds.iter().filter(is_one).map(entry).collect()
    };
    let stored = |build: &Build| {
        let row = bson::serialize_to_bson(&build.entry).map_err(std::io::Error::other)?;
        Ok(StoredBuild { role: build.role, number: build.number, row: row.into_canonical_extjson() })
    };
    let journal = ConfigJournal {
        version: 1,
        staged_indexes: entries(Role::Staged, IndexKind::Search),
        indexes: entries(Role::Live, IndexKind::Search),
        deleted_indexes: [],
        staged_vector_indexes: entries(Role::Staged, IndexKind::VectorSearch),
        vector_indexes: entries(Role::Live, IndexKind::VectorSearch),
        deleted_vector_indexes: [],
        builds: builds.iter().map(stored).collect::<std::io::Result<_>>()?,
    };
    Ok(serde_json::to_vec(&journal)?)
}

/// Checks the dynamic feature flags journal of the last run and replaces it with the flags of
/// this run. A journal that does not parse is logged and replaced all the same.
pub fn refresh_feature_flags(data_path: &Path) -> std::io::Result<()> {
    let path = data_path.join(FLAGS_JOURNAL);
    if let Ok(text) = std::fs::read_to_string(&path)
        && let Err(e) = serde_json::from_str::<FeatureFlags>(&text)
    {
        crate::error!(LOGGER, "failed to initialize feature flags from config journal", "stack_trace" => e.to_string());
    }
    let mut flags: std::collections::BTreeMap<&str, bool> = DEFAULT_FLAGS.map(|name| (name, true)).into();
    let overrides = crate::overrides::get().into_iter().flat_map(|o| &o.dynamic_feature_flags);
    flags.extend(overrides.map(|(name, on)| (name.as_str(), *on)));
    let flag = |(name, on): (&str, bool)| FeatureFlag {
        feature_flag_name: name.to_owned(),
        phase: Some(if on { "ENABLED" } else { "DISABLED" }.to_owned()),
        allowed_list: Vec::new(),
        blocked_list: Vec::new(),
        rollout_percentage: Some(if on { 100 } else { 0 }),
        scope: Some("MONGOT_CLUSTER".to_owned()),
    };
    crate::info!(LOGGER, "Writing dynamicFeatureFlags from initialConfCall to dynamicFeatureflagJournal");
    let journal = FeatureFlags { dynamic_feature_flags: flags.into_iter().map(flag).collect() };
    std::fs::write(path, serde_json::to_vec(&journal)?)
}

/// `JsonCodec`'s lossy relaxed JSON: an ObjectId is its hex string and a UUID its text.
pub fn lossy_json(value: &bson::Bson) -> Value {
    use bson::Bson;
    match value {
        Bson::ObjectId(id) => json!(id.to_hex()),
        Bson::Binary(binary) if binary.to_uuid().is_ok() => {
            json!(binary.to_uuid().ok().map(|u| u.to_string()))
        }
        Bson::Document(document) => document.iter().map(|(key, value)| (key.clone(), lossy_json(value))).collect(),
        Bson::Array(items) => items.iter().map(lossy_json).collect(),
        other => other.clone().into_relaxed_extjson(),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn scratch(name: &str, journal: Option<&str>) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!("mongot-journal-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        journal.inspect(|content| std::fs::write(directory.join(CONFIG_JOURNAL), content).unwrap());
        directory
    }

    #[rstest]
    #[case("missing", None, (0, 0))]
    #[case("quarantine", Some(r#"{"version": 1, "indexes": [{"index": {"indexID": "6b21c2f7d99f26e9ff2f70de", "mappings": "unparseable"}}, {"index": {"mappings": {}}, "generation": {"formatVersion": 5}}]}"#), (1, 1))]
    fn journals_are_counted(#[case] name: &str, #[case] content: Option<&str>, #[case] counts: (usize, usize)) {
        let last = read(&scratch(name, content)).unwrap();
        assert_eq!((last.indexes, last.quarantined.len()), counts);
    }

    #[rstest]
    #[case("not-json", "{ this is not json", "Failed to parse:{ this is not json")]
    #[case("version", r#"{"version": 2, "indexes": []}"#, "\"version\" must be set to 1 for this config format.")]
    #[case(
        "format",
        r#"{"version": 1, "indexes": [{"index": {"mappings": {}}, "generation": {"formatVersion": 4}}]}"#,
        "Index format version is not supported: 4"
    )]
    fn unusable_journals_are_rejected(#[case] name: &str, #[case] content: &str, #[case] message: &str) {
        assert_eq!(read(&scratch(name, Some(content))).unwrap_err().to_string(), message);
    }

    #[rstest]
    #[case(r#"{"dynamicFeatureFlags": [{"featureFlagName": "a", "phase": "CONTROLLED", "allowedList": [{"$oid": "65a0000000000000000000a1"}], "rolloutPercentage": 10}]}"#, true)]
    #[case(r#"{"dynamicFeatureFlags": [{"featureFlagName": "a", "rolloutPercentage": "ten"}]}"#, false)]
    #[case("garbage", false)]
    fn feature_flag_journals_are_checked(#[case] content: &str, #[case] valid: bool) {
        assert_eq!(serde_json::from_str::<FeatureFlags>(content).is_ok(), valid);
    }

    #[test]
    fn lossy_json_writes_ids_as_text() {
        let id = bson::oid::ObjectId::parse_str("6b21c2f7d99f26e9ff2f70de").unwrap();
        let uuid = bson::Uuid::parse_str("c0ffee00-0000-4000-8000-000000000001").unwrap();
        let value = lossy_json(&bson::bson!({"indexID": id, "collectionUUID": uuid, "n": 1_i64}));
        assert_eq!(value, json!({"indexID": "6b21c2f7d99f26e9ff2f70de", "collectionUUID": "c0ffee00-0000-4000-8000-000000000001", "n": 1}));
    }

    #[test]
    fn a_restart_reads_the_builds_with_their_exact_definitions() {
        let directory = scratch("builds", None);
        let definition = bson::doc! {
            "indexID": bson::oid::ObjectId::new(), "view": {"effectivePipeline": [{"$match": {"at": bson::DateTime::now(), "n": 1_i64, "m": 1, "d": 1.0}}]},
            "mappings": {"z": true, "a": false},
        };
        let build = |role, number, kind: &str| {
            let mut definition = definition.clone();
            definition.insert("type", kind);
            let key = crate::model::IndexKey { collection_uuid: bson::Uuid::new(), index_name: "default".into() };
            let entry =
                CatalogEntry { key, index_id: bson::oid::ObjectId::new(), schema_version: 1, definition, customer_definition: None };
            Build { role, number, entry }
        };
        let builds = vec![build(Role::Live, 3, "search"), build(Role::Staged, 4, "vectorSearch")];
        Journal::new(&directory).record(&builds).unwrap();
        assert_eq!(read(&directory).unwrap().builds, builds);
        let text = std::fs::read_to_string(directory.join(CONFIG_JOURNAL)).unwrap();
        let journal: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(journal["indexes"][0]["generation"], json!({"userVersion": 3, "formatVersion": 6}));
        assert_eq!(journal["stagedVectorIndexes"][0]["generation"], json!({"userVersion": 4, "formatVersion": 6}));
    }

    #[test]
    fn a_quarantined_index_has_no_build_to_go_on_with() {
        let directory = scratch("quarantined-build", None);
        let build = |name: &str, number| {
            let collection_uuid = bson::Uuid::new();
            let definition = bson::doc! {
                "indexID": bson::oid::ObjectId::new(), "name": name, "database": "test", "collectionUUID": collection_uuid,
                "type": "search", "mappings": {"dynamic": true},
            };
            let key = crate::model::IndexKey { collection_uuid, index_name: name.into() };
            let entry =
                CatalogEntry { key, index_id: bson::oid::ObjectId::new(), schema_version: 1, definition, customer_definition: None };
            Build { role: Role::Live, number, entry }
        };
        let (broken, kept) = (build("broken", 0), build("kept", 1));
        Journal::new(&directory).record(&[broken.clone(), kept.clone()]).unwrap();
        let path = directory.join(CONFIG_JOURNAL);
        let mut journal: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = journal["indexes"].as_array_mut().unwrap().iter_mut().find(|entry| entry["index"]["name"] == "broken").unwrap();
        entry["index"]["mappings"] = json!("unparseable");
        std::fs::write(&path, journal.to_string()).unwrap();
        let last = read(&directory).unwrap();
        assert_eq!(last.quarantined.iter().map(|index| index.name.as_str()).collect::<Vec<_>>(), ["broken"]);
        assert_eq!(last.builds, [kept]);
    }
}
