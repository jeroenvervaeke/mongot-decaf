//! The workload file as written, before the checks that turn it into [`super::Workload`].

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_norway::Value;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct File {
    pub workloads: Vec<Workload>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Workload {
    pub id: String,
    pub title: String,
    pub dataset: Dataset,
    #[serde(default)]
    pub mongot: Option<Mongot>,
    pub index: Index,
    pub rounds: u32,
    #[serde(default)]
    pub warmup: Option<Warmup>,
    pub phases: Vec<Phase>,
    #[serde(default)]
    pub mixes: BTreeMap<String, Vec<MixEntry>>,
    pub measure: Vec<super::Measure>,
    #[serde(default)]
    pub correctness_sample: Option<f64>,
    #[serde(default)]
    pub report: bool,
    #[serde(default)]
    pub embedding: Option<super::Embedding>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum Dataset {
    Named(String),
    Generated {
        id: String,
        count: u64,
        #[serde(default)]
        collections: Option<u32>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mongot {
    #[serde(default)]
    pub config: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Index {
    pub ns: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: super::IndexType,
    pub definition: Value,
    pub from: super::IndexSource,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Warmup {
    pub duration_sec: u64,
    #[serde(default)]
    pub rate: Option<f64>,
    #[serde(default)]
    pub queries: Option<super::Queries>,
    #[serde(default)]
    pub writes: Option<super::Writes>,
    #[serde(default)]
    pub probe: Option<super::Probe>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Phase {
    pub name: String,
    #[serde(default)]
    pub duration_sec: Option<u64>,
    #[serde(default)]
    pub load: Option<super::Load>,
    #[serde(default)]
    pub until: Option<super::Until>,
    #[serde(default)]
    pub ramp: Option<super::Ramp>,
    #[serde(default)]
    pub action: Option<super::Action>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct MixEntry {
    pub weight: u32,
    pub class: String,
    #[serde(default)]
    pub query: Option<Value>,
    #[serde(default)]
    pub vector_query: Option<Value>,
    #[serde(default)]
    pub limit: Option<u32>,
}
