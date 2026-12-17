//! Workloads: the YAML files in `benchmarks/workloads/`, as `workload-format.md` defines them.

mod raw;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_norway::Value;

use crate::query::{QueryTemplate, TemplateError};

/// Pairs of rounds a workload needs to be gated.
pub const MIN_GATED_ROUNDS: u32 = 5;

/// One workload: data, index, load and what to measure.
#[derive(Debug, Clone)]
pub struct Workload {
    pub id: String,
    pub title: String,
    pub dataset: DatasetRef,
    /// Merged over `conformance/base-config.yaml`.
    pub mongot_config: Option<Value>,
    pub index: IndexSpec,
    pub rounds: u32,
    pub warmup: Option<Warmup>,
    pub phases: Vec<Phase>,
    pub mixes: BTreeMap<String, Vec<MixEntry>>,
    pub measure: Vec<Measure>,
    pub correctness_sample: f64,
    /// Measured and reported, never gated.
    pub report: bool,
    pub embedding: Option<Embedding>,
}

/// The data a workload runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatasetRef {
    /// A prepared dataset from `datasets.yaml`.
    Named(String),
    /// A dataset the harness generates, such as `synthetic-crud`.
    Generated {
        id: String,
        count: u64,
        collections: Option<u32>,
    },
}

#[derive(Debug, Clone)]
pub struct IndexSpec {
    /// May end in `_*` for one index per generated collection.
    pub ns: String,
    pub name: String,
    pub kind: IndexType,
    pub definition: QueryTemplate,
    pub from: IndexSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IndexType {
    Search,
    VectorSearch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IndexSource {
    /// Create the index and wait for READY before warm-up.
    Build,
    /// Start on a prepared data directory.
    Fixture,
}

/// Warm-up: never measured.
#[derive(Debug, Clone)]
pub struct Warmup {
    pub duration: Duration,
    pub load: Load,
}

/// A phase of a workload.
#[derive(Debug, Clone)]
pub enum Phase {
    /// Load at fixed rates for a duration, or until an index is ready.
    Fixed {
        name: String,
        duration: Duration,
        load: Load,
        until: Option<Until>,
    },
    /// Raise the query rate until p99 passes the budget.
    Ramp {
        name: String,
        ramp: Ramp,
        load: Load,
    },
    /// Restart or kill mongot and measure startup.
    Action { name: String, action: Action },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Load {
    #[serde(default)]
    pub queries: Option<Queries>,
    #[serde(default)]
    pub writes: Option<Writes>,
    #[serde(default)]
    pub probe: Option<Probe>,
    #[serde(default)]
    pub create_index: Option<CreateIndex>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Queries {
    pub mix: String,
    /// Queries per second; absent in ramp phases.
    #[serde(default)]
    pub rate: Option<f64>,
    #[serde(default)]
    pub drain_cursor: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Writes {
    pub kind: WriteKind,
    pub rate: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WriteKind {
    Insert,
    Update,
    Delete,
    /// 50% inserts, 40% updates, 10% deletes.
    Mixed,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    pub rate: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateIndex {
    pub name: String,
    pub definition: Value,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Until {
    pub index_ready: String,
    pub max_sec: u64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Ramp {
    pub from: f64,
    pub to: f64,
    pub step: f64,
    pub step_sec: u64,
    pub budget_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Action {
    /// SIGTERM, then start.
    Restart,
    /// SIGKILL, then start.
    Kill,
}

/// One entry of a query mix.
#[derive(Debug, Clone)]
pub struct MixEntry {
    pub weight: u32,
    pub class: String,
    pub body: QueryBody,
    /// Documents per query; 10 when absent.
    pub limit: u32,
}

/// What a mix entry sends.
#[derive(Debug, Clone)]
pub enum QueryBody {
    /// The `query` of a `search` command.
    Search(QueryTemplate),
    /// The inline fields of a `vectorSearch` command.
    Vector(QueryTemplate),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Measure {
    Latency,
    Throughput,
    Shedding,
    Recall,
    SyncTime,
    Visibility,
    Resources,
    Startup,
}

/// Settings of the fake embedding provider.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Embedding {
    pub latency_ms: u64,
    pub rate_limit_per_sec: u32,
    pub dimensions: u32,
}

/// A workload file that cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("cannot read {0}: {1}")]
    Read(PathBuf, std::io::Error),
    #[error("{0} is not YAML: {1}")]
    Yaml(PathBuf, serde_norway::Error),
    #[error("{0}: a merge key does not name a mapping")]
    Merge(PathBuf),
    #[error("{0}: {1}")]
    Invalid(PathBuf, InvalidWorkload),
}

/// A workload that breaks a rule of the format.
#[derive(Debug, thiserror::Error)]
pub enum InvalidWorkload {
    #[error("{id}: phase {phase} has {problem}")]
    Phase {
        id: String,
        phase: String,
        problem: &'static str,
    },
    #[error("{id}: mix {mix} is not defined")]
    UnknownMix { id: String, mix: String },
    #[error("{id}: mix entry {class} needs exactly one of query and vectorQuery")]
    MixBody { id: String, class: String },
    #[error("{id}: {class}: {source}")]
    Template {
        id: String,
        class: String,
        source: TemplateError,
    },
    #[error("{id}: gated workloads need at least {MIN_GATED_ROUNDS} rounds, not {rounds}")]
    TooFewRounds { id: String, rounds: u32 },
    #[error("{id}: correctnessSample must be between 0 and 1, not {value}")]
    Sample { id: String, value: f64 },
    #[error("{id}: duplicate workload id")]
    Duplicate { id: String },
}

/// Reads every workload of one file.
pub fn load_file(path: &Path) -> Result<Vec<Workload>, LoadError> {
    let text = std::fs::read_to_string(path).map_err(|e| LoadError::Read(path.to_owned(), e))?;
    parse(&text).map_err(|e| match e {
        ParseError::Yaml(e) => LoadError::Yaml(path.to_owned(), e),
        ParseError::Merge => LoadError::Merge(path.to_owned()),
        ParseError::Invalid(e) => LoadError::Invalid(path.to_owned(), e),
    })
}

/// Reads every workload file of `dir`, in file name order, and checks that ids are unique.
pub fn load_dir(dir: &Path) -> Result<Vec<Workload>, LoadError> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| LoadError::Read(dir.to_owned(), e))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "yaml"))
        .collect();
    paths.sort();
    let mut all: Vec<Workload> = Vec::new();
    for path in paths {
        for workload in load_file(&path)? {
            if all.iter().any(|w| w.id == workload.id) {
                return Err(LoadError::Invalid(
                    path,
                    InvalidWorkload::Duplicate { id: workload.id },
                ));
            }
            all.push(workload);
        }
    }
    Ok(all)
}

/// A workload text that cannot be parsed.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error(transparent)]
    Yaml(#[from] serde_norway::Error),
    #[error("a merge key does not name a mapping")]
    Merge,
    #[error(transparent)]
    Invalid(#[from] InvalidWorkload),
}

/// Parses the text of a workload file: drops `x-` keys, applies merge keys and checks every
/// workload.
pub fn parse(text: &str) -> Result<Vec<Workload>, ParseError> {
    let mut value: Value = serde_norway::from_str(text)?;
    if let Value::Mapping(map) = &mut value {
        map.retain(|key, _| !key.as_str().is_some_and(|k| k.starts_with("x-")));
    }
    let value = runner::template::apply_merge_keys(value).map_err(|_merge| ParseError::Merge)?;
    let file: raw::File = serde_norway::from_value(value)?;
    file.workloads
        .into_iter()
        .map(Workload::try_from)
        .collect::<Result<_, _>>()
        .map_err(ParseError::Invalid)
}

impl Workload {
    /// Whether the workload is compared with the pass rules.
    pub fn is_gated(&self) -> bool {
        !self.report
    }

    pub fn measures(&self, measure: Measure) -> bool {
        self.measure.contains(&measure)
    }
}

impl TryFrom<raw::Workload> for Workload {
    type Error = InvalidWorkload;

    fn try_from(raw: raw::Workload) -> Result<Self, Self::Error> {
        let id = raw.id;
        if !raw.report && raw.rounds < MIN_GATED_ROUNDS {
            return Err(InvalidWorkload::TooFewRounds {
                id,
                rounds: raw.rounds,
            });
        }
        let correctness_sample = raw.correctness_sample.unwrap_or(0.0);
        if !(0.0..=1.0).contains(&correctness_sample) {
            return Err(InvalidWorkload::Sample {
                id,
                value: correctness_sample,
            });
        }
        let mixes = raw
            .mixes
            .into_iter()
            .map(|(name, entries)| {
                let entries = entries
                    .into_iter()
                    .map(|e| mix_entry(&id, e))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((name, entries))
            })
            .collect::<Result<BTreeMap<_, _>, InvalidWorkload>>()?;
        let phases = raw
            .phases
            .into_iter()
            .map(|p| phase(&id, p))
            .collect::<Result<Vec<_>, _>>()?;
        let warmup = raw.warmup.map(|w| warmup(&mixes, w));
        let used_mixes = phases
            .iter()
            .filter_map(Phase::load)
            .chain(warmup.iter().map(|w| &w.load))
            .filter_map(|l| l.queries.as_ref());
        for queries in used_mixes {
            if !mixes.contains_key(&queries.mix) {
                return Err(InvalidWorkload::UnknownMix {
                    id,
                    mix: queries.mix.clone(),
                });
            }
        }
        let index = raw.index;
        let definition = QueryTemplate::parse(&index.definition).map_err(|source| {
            InvalidWorkload::Template {
                id: id.clone(),
                class: "index".into(),
                source,
            }
        })?;
        Ok(Self {
            id,
            title: raw.title,
            dataset: match raw.dataset {
                raw::Dataset::Named(name) => DatasetRef::Named(name),
                raw::Dataset::Generated {
                    id,
                    count,
                    collections,
                } => DatasetRef::Generated {
                    id,
                    count,
                    collections,
                },
            },
            mongot_config: raw.mongot.and_then(|m| m.config),
            index: IndexSpec {
                ns: index.ns,
                name: index.name,
                kind: index.kind,
                definition,
                from: index.from,
            },
            rounds: raw.rounds,
            warmup,
            phases,
            mixes,
            measure: raw.measure,
            correctness_sample,
            report: raw.report,
            embedding: raw.embedding,
        })
    }
}

impl Phase {
    pub fn name(&self) -> &str {
        match self {
            Self::Fixed { name, .. } | Self::Ramp { name, .. } | Self::Action { name, .. } => name,
        }
    }

    pub fn load(&self) -> Option<&Load> {
        match self {
            Self::Fixed { load, .. } | Self::Ramp { load, .. } => Some(load),
            Self::Action { .. } => None,
        }
    }
}

fn phase(id: &str, raw: raw::Phase) -> Result<Phase, InvalidWorkload> {
    let problem = |problem| InvalidWorkload::Phase {
        id: id.to_owned(),
        phase: raw.name.clone(),
        problem,
    };
    match (raw.duration_sec, raw.ramp, raw.action) {
        (Some(seconds), None, None) => Ok(Phase::Fixed {
            name: raw.name,
            duration: Duration::from_secs(seconds),
            load: raw.load.unwrap_or_default(),
            until: raw.until,
        }),
        (None, Some(ramp), None) => {
            let load = raw.load.unwrap_or_default();
            if load.queries.is_none() {
                return Err(problem("a ramp without queries"));
            }
            if raw.until.is_some() {
                return Err(problem("until on a ramp"));
            }
            Ok(Phase::Ramp {
                name: raw.name,
                ramp,
                load,
            })
        }
        (None, None, Some(action)) => {
            if raw.load.is_some() || raw.until.is_some() {
                return Err(problem("load or until on an action"));
            }
            Ok(Phase::Action {
                name: raw.name,
                action,
            })
        }
        (None, None, None) => Err(problem("none of durationSec, ramp and action")),
        (Some(_), Some(_), _) | (Some(_), None, Some(_)) | (None, Some(_), Some(_)) => {
            Err(problem("more than one of durationSec, ramp and action"))
        }
    }
}

/// `rate` in a warm-up is short for `queries.rate` with the first mix.
fn warmup(mixes: &BTreeMap<String, Vec<MixEntry>>, raw: raw::Warmup) -> Warmup {
    let queries = raw.queries.or_else(|| {
        let rate = raw.rate?;
        let mix = mixes.keys().next()?.clone();
        Some(Queries {
            mix,
            rate: Some(rate),
            drain_cursor: false,
        })
    });
    Warmup {
        duration: Duration::from_secs(raw.duration_sec),
        load: Load {
            queries,
            writes: raw.writes,
            probe: raw.probe,
            create_index: None,
        },
    }
}

fn mix_entry(id: &str, raw: raw::MixEntry) -> Result<MixEntry, InvalidWorkload> {
    let template = |value: &Value| {
        QueryTemplate::parse(value).map_err(|source| InvalidWorkload::Template {
            id: id.to_owned(),
            class: raw.class.clone(),
            source,
        })
    };
    let body = match (&raw.query, &raw.vector_query) {
        (Some(q), None) => QueryBody::Search(template(q)?),
        (None, Some(q)) => QueryBody::Vector(template(q)?),
        (Some(_), Some(_)) | (None, None) => {
            return Err(InvalidWorkload::MixBody {
                id: id.to_owned(),
                class: raw.class,
            });
        }
    };
    Ok(MixEntry {
        weight: raw.weight,
        class: raw.class,
        body,
        limit: raw.limit.unwrap_or(10),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workloads_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benchmarks/workloads")
    }

    #[test]
    fn every_committed_workload_parses() {
        let all = load_dir(&workloads_dir()).unwrap();
        let ids: Vec<&str> = all.iter().map(|w| w.id.as_str()).collect();
        assert!(ids.contains(&"text-latency-mix"));
        assert!(ids.contains(&"vector-ann-1536"));
        assert!(ids.contains(&"restart-recovery"));
        assert_eq!(ids.len(), 21);
    }

    #[test]
    fn merge_keys_override_the_anchor() {
        let all = load_dir(&workloads_dir()).unwrap();
        let ann = all
            .iter()
            .find(|w| w.id == "vector-ann-unquantized")
            .unwrap();
        let QueryBody::Vector(QueryTemplate::Document(fields)) = &ann.mixes["ann1000"][0].body
        else {
            panic!("not a vector query")
        };
        let candidates = fields.iter().find(|(k, _)| k == "numCandidates").unwrap();
        assert_eq!(candidates.1, QueryTemplate::Scalar(bson::Bson::Int32(1000)));
    }

    #[test]
    fn warmup_rate_uses_the_first_mix() {
        let all = load_dir(&workloads_dir()).unwrap();
        let mix = all.iter().find(|w| w.id == "text-latency-mix").unwrap();
        let queries = mix.warmup.as_ref().unwrap().load.queries.as_ref().unwrap();
        assert_eq!(
            (queries.mix.as_str(), queries.rate),
            ("textMix", Some(200.0))
        );
    }

    #[test]
    fn rejects_a_phase_with_two_kinds() {
        let text = r"
workloads:
  - id: w
    title: t
    dataset: d
    index: { ns: a.b, name: i, type: search, from: build, definition: {} }
    rounds: 5
    phases: [ { name: p, durationSec: 1, action: kill } ]
    measure: [ startup ]
";
        assert!(matches!(
            parse(text),
            Err(ParseError::Invalid(InvalidWorkload::Phase { .. }))
        ));
    }

    #[test]
    fn rejects_too_few_rounds_unless_reported() {
        let text = |report: bool| {
            format!(
                "workloads:\n  - {{ id: w, title: t, dataset: d, report: {report}, rounds: 2, phases: [], measure: [syncTime], index: {{ ns: a.b, name: i, type: search, from: build, definition: {{}} }} }}\n"
            )
        };
        assert!(matches!(
            parse(&text(false)),
            Err(ParseError::Invalid(InvalidWorkload::TooFewRounds { .. }))
        ));
        assert!(parse(&text(true)).is_ok());
    }
}
