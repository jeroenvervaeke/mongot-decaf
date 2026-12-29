//! One entry of a `$listSearchIndexes` reply: the catalog row and what every active host
//! reports about it, combined into the statuses users see (`IndexEntryMapper`, `IndexMapper`).

use std::collections::BTreeMap;

use bson::Document;
use serde::Serialize;
use serde_with::skip_serializing_none;

use crate::definition::IndexKind;
use crate::model::{CatalogEntry, Detail, GenerationStats, StatsRow, Status, SynonymStatus};
use crate::stored::{self, Lineage, StoredDefinition, UnknownFields};

/// User-visible statuses, in the order of the priority that combines hosts: the highest wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum External {
    DoesNotExist,
    Ready,
    Building,
    Pending,
    Stale,
    Failed,
}

impl From<Status> for External {
    fn from(status: Status) -> Self {
        match status {
            Status::NotStarted | Status::Unknown => External::Pending,
            Status::InitialSync => External::Building,
            Status::Stale | Status::RecoveringTransient | Status::RecoveringNonTransient => External::Stale,
            Status::Steady => External::Ready,
            Status::Failed => External::Failed,
            Status::DoesNotExist => External::DoesNotExist,
        }
    }
}

/// User-visible synonym mapping statuses, lowest priority first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ExternalSynonym {
    Building,
    Ready,
    Failed,
}

impl From<SynonymStatus> for ExternalSynonym {
    fn from(status: SynonymStatus) -> Self {
        match status {
            SynonymStatus::Ready => ExternalSynonym::Ready,
            SynonymStatus::Failed | SynonymStatus::Invalid => ExternalSynonym::Failed,
            _ => ExternalSynonym::Building,
        }
    }
}

#[skip_serializing_none]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Listed<'a> {
    id: String,
    name: &'a str,
    #[serde(rename = "type")]
    kind: IndexKind,
    status: External,
    queryable: bool,
    latest_definition_version: Version,
    latest_definition: &'a Document,
    status_detail: Vec<HostDetail<'a>>,
    synonym_mapping_status: Option<ExternalSynonym>,
    synonym_mapping_status_detail: Option<Vec<SynonymDetail>>,
    num_docs: Option<i64>,
}

#[skip_serializing_none]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HostDetail<'a> {
    hostname: &'a str,
    status: External,
    queryable: bool,
    main_index: Option<GenerationDetail>,
    staged_index: Option<GenerationDetail>,
}

#[skip_serializing_none]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GenerationDetail {
    status: External,
    queryable: bool,
    synonym_mapping_status: Option<ExternalSynonym>,
    synonym_mapping_status_details: Option<Vec<SynonymDetail>>,
    definition_version: Version,
    definition: Option<Document>,
    message: Option<String>,
}

/// A version outside int32 is shown as 0, and a definition without a creation time as created now.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Version {
    version: i32,
    created_at: bson::DateTime,
}

impl Version {
    fn of(definition: &Document) -> Self {
        let version = i32::try_from(stored::version(definition)).unwrap_or(0);
        Self { version, created_at: stored::created_at(definition) }
    }
}

#[skip_serializing_none]
#[derive(Serialize)]
struct SynonymDetail {
    status: Option<ExternalSynonym>,
    queryable: bool,
    message: Option<String>,
}

/// The list entry of one index. `hosts` are the stats rows of the active servers by host name.
pub fn listed<'a>(entry: &'a CatalogEntry, hosts: Vec<(&'a str, StatsRow)>, num_docs: Option<i64>) -> Listed<'a> {
    let latest = stored::version(&entry.definition);
    let kind = Lineage::read(&entry.definition).unwrap_or_default().kind;
    let readable = |(host, row)| Some((host, without_unreadable(row)?));
    let hosts: Vec<(&str, StatsRow)> = hosts.into_iter().filter_map(readable).collect();
    let rows = || hosts.iter().map(|(_, row)| row);
    let mains: Vec<&GenerationStats> = rows().filter_map(|row| row.main_index.as_ref()).collect();
    let statuses = mains.iter().map(|main| main.status.status_code);
    let mut existing = statuses.filter(|status| *status != Status::DoesNotExist).peekable();
    let mut synonyms: BTreeMap<&str, Vec<&Detail<SynonymStatus>>> = BTreeMap::new();
    for mappings in mains.iter().filter_map(|main| main.synonym_detailed_status_map.as_ref()) {
        for (name, detail) in mappings {
            synonyms.entry(name).or_default().push(detail);
        }
    }
    let synonyms: Vec<SynonymDetail> = synonyms.values().map(|hosts| synonym_detail(hosts)).collect();
    let status = rows().map(|row| host_status(row, latest).into()).max();
    let details = hosts.iter().map(|(host, row)| host_detail(host, row, latest));
    Listed {
        id: entry.index_id.to_hex(),
        name: &entry.key.index_name,
        kind,
        status: status.unwrap_or(External::Pending),
        queryable: existing.peek().is_some() && existing.all(Status::can_service_queries),
        latest_definition_version: Version::of(&entry.definition),
        latest_definition: entry.customer_definition.as_ref().unwrap_or(&entry.definition),
        status_detail: details.collect(),
        synonym_mapping_status: mains.iter().filter_map(|main| synonym_status(main)).max(),
        synonym_mapping_status_detail: Some(synonyms).filter(|synonyms| !synonyms.is_empty()),
        num_docs,
    }
}

/// The status of an index on one host, from its serving and its staged generation
/// (`IndexMapper.calculateStatus`).
fn host_status(row: &StatsRow, latest: i64) -> Status {
    let Some(main) = &row.main_index else {
        return Status::Unknown;
    };
    let is_latest = |generation: &GenerationStats| stored::version(&generation.definition) == latest;
    let main_status = main.status.status_code;
    let staged_status = row.staged_index.as_ref().map_or(Status::DoesNotExist, |s| s.status.status_code);
    let staged = External::from(staged_status);
    let staged_is_latest = row.staged_index.as_ref().is_some_and(is_latest);
    match External::from(main_status) {
        External::Pending | External::Building => main_status,
        External::DoesNotExist if matches!(staged, External::Ready | External::Stale) => Status::InitialSync,
        External::DoesNotExist => staged_status,
        External::Ready | External::Failed if is_latest(main) => main_status,
        External::Ready | External::Failed if staged_is_latest && staged == External::Failed => Status::Failed,
        External::Ready | External::Failed => Status::InitialSync,
        External::Stale if is_latest(main) && matches!(staged, External::Building | External::Ready) => Status::InitialSync,
        External::Stale if is_latest(main) || staged == External::Failed => main_status,
        External::Stale => Status::InitialSync,
    }
}

/// A generation is readable when it carries the user's definition or a definition that parses.
/// Unreadable generations are left out, and a host without a readable one is left out whole.
fn without_unreadable(mut row: StatsRow) -> Option<StatsRow> {
    let readable = |g: &GenerationStats| g.user_definition.is_some() || external_definition(g).is_some();
    row.main_index = row.main_index.filter(readable);
    row.staged_index = row.staged_index.filter(readable);
    (row.main_index.is_some() || row.staged_index.is_some()).then_some(row)
}

fn external_definition(generation: &GenerationStats) -> Option<Document> {
    let stored = StoredDefinition::parse(&generation.definition, UnknownFields::Allow).ok()?;
    Some(stored.definition.to_external())
}

fn host_detail<'a>(hostname: &'a str, row: &StatsRow, latest: i64) -> HostDetail<'a> {
    let main = row.main_index.as_ref();
    HostDetail {
        hostname,
        status: host_status(row, latest).into(),
        queryable: main.is_some_and(|main| main.status.status_code.can_service_queries()),
        main_index: main.map(generation_detail),
        staged_index: row.staged_index.as_ref().map(generation_detail),
    }
}

fn generation_detail(generation: &GenerationStats) -> GenerationDetail {
    let status = generation.status.status_code;
    let synonyms = generation.synonym_detailed_status_map.iter().flatten();
    let synonyms: Vec<SynonymDetail> = synonyms.map(|(_, detail)| synonym_detail(&[detail])).collect();
    GenerationDetail {
        status: status.into(),
        queryable: status.can_service_queries(),
        synonym_mapping_status: synonym_status(generation),
        synonym_mapping_status_details: Some(synonyms).filter(|synonyms| !synonyms.is_empty()),
        definition_version: Version::of(&generation.definition),
        definition: generation.user_definition.clone().or_else(|| external_definition(generation)),
        message: generation.status.message.clone(),
    }
}

/// The highest-priority status among a generation's synonym mappings.
fn synonym_status(generation: &GenerationStats) -> Option<ExternalSynonym> {
    let mappings = generation.synonym_detailed_status_map.as_ref()?;
    mappings.values().map(|mapping| mapping.status_code.into()).max()
}

/// One synonym mapping as its hosts report it: the highest-priority status with its message,
/// and queryable only when it is ready on every host.
fn synonym_detail(hosts: &[&Detail<SynonymStatus>]) -> SynonymDetail {
    let ready = |host: &&Detail<SynonymStatus>| matches!(host.status_code, SynonymStatus::Ready | SynonymStatus::ReadyUpdating);
    // `max_by_key` takes the last of equals, the reference the first.
    let highest = hosts.iter().rev().max_by_key(|host| ExternalSynonym::from(host.status_code));
    SynonymDetail {
        status: highest.map(|host| host.status_code.into()),
        queryable: hosts.iter().all(ready),
        message: highest.and_then(|host| host.message.clone()),
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;
    use bson::oid::ObjectId;
    use rstest::rstest;

    use super::*;
    use crate::model::StatsKey;

    fn generation(status: Status, version: i64) -> GenerationStats {
        GenerationStats {
            status: Detail::new(status, None),
            definition: doc! {"definitionVersion": version},
            user_definition: Some(doc! {}),
            synonym_detailed_status_map: None,
        }
    }

    /// The catalog is at version 2; `main` and `staged` are a status and a definition version.
    #[rstest]
    #[case((Status::Steady, 2), None, Status::Steady)]
    #[case((Status::InitialSync, 2), None, Status::InitialSync)]
    #[case((Status::Steady, 1), Some((Status::InitialSync, 2)), Status::InitialSync)]
    #[case((Status::Steady, 1), Some((Status::Failed, 2)), Status::Failed)]
    #[case((Status::Steady, 1), None, Status::InitialSync)]
    #[case((Status::Stale, 2), Some((Status::Steady, 2)), Status::InitialSync)]
    #[case((Status::Stale, 2), Some((Status::Failed, 2)), Status::Stale)]
    #[case((Status::RecoveringTransient, 1), Some((Status::Failed, 2)), Status::RecoveringTransient)]
    #[case((Status::Stale, 1), None, Status::InitialSync)]
    #[case((Status::DoesNotExist, 2), Some((Status::Steady, 2)), Status::InitialSync)]
    #[case((Status::DoesNotExist, 2), None, Status::DoesNotExist)]
    fn a_host_status_combines_the_serving_and_the_staged_generation(
        #[case] main: (Status, i64),
        #[case] staged: Option<(Status, i64)>,
        #[case] expected: Status,
    ) {
        let row = StatsRow {
            key: StatsKey { server_id: ObjectId::new(), index_id: ObjectId::new() },
            kind: "SEARCH".to_owned(),
            main_index: Some(generation(main.0, main.1)),
            staged_index: staged.map(|(status, version)| generation(status, version)),
        };
        assert_eq!(host_status(&row, 2), expected);
    }

    #[test]
    fn a_synonym_mapping_shows_its_worst_host_and_is_queryable_when_all_are_ready() {
        let host = |status_code, message: Option<&str>| Detail::new(status_code, message.map(str::to_owned));
        let (ready, failed) = (host(SynonymStatus::Ready, None), host(SynonymStatus::Failed, Some("gone")));
        let detail = synonym_detail(&[&ready, &failed]);
        assert_eq!(bson::serialize_to_document(&detail).unwrap(), doc! {"status": "FAILED", "queryable": false, "message": "gone"});
        let detail = synonym_detail(&[&ready, &host(SynonymStatus::SyncEnqueued, None)]);
        assert_eq!(bson::serialize_to_document(&detail).unwrap(), doc! {"status": "READY", "queryable": false});
    }
}
