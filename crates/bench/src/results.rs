//! What a round records, as the report and the statistics read it. Rounds are written as JSON, one
//! file per round, so a session can be reported again without running it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::correctness::Sample;
use crate::environment::ResourceSummary;
use crate::recorder::ClassSummary;

/// Which side of the comparison a round ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Side {
    A,
    B,
}

/// One round: one binary on one workload in one pair.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoundResult {
    pub workload: String,
    pub pair: u32,
    pub side: Side,
    pub image: String,
    /// Time from `createSearchIndexes` to READY for every index, for `index.from: build`.
    pub sync_time_secs: Option<f64>,
    pub docs_per_sec: Option<f64>,
    /// Time to the gRPC port and to READY when mongot started on a prepared directory.
    pub initial_startup: Option<Startup>,
    pub phases: BTreeMap<String, PhaseResult>,
    pub resources: Option<ResourceSummary>,
    pub index_bytes: Option<u64>,
    pub samples: Vec<Sample>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Startup {
    pub port_open_secs: f64,
    pub ready_secs: f64,
}

/// What one phase recorded.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhaseResult {
    /// Latency per class, and `*` over all classes, in direct mode.
    pub classes: BTreeMap<String, ClassSummary>,
    /// Completed queries per second.
    pub throughput: Option<f64>,
    /// For a ramp: the highest rate with p99 within budget.
    pub max_rate: Option<f64>,
    /// For a ramp: the lowest rate at which mongot shed load.
    pub shedding_from: Option<f64>,
    /// Ramp steps: rate, p99 and error rate.
    pub steps: Vec<RampStep>,
    pub visibility: Option<ClassSummary>,
    pub writes: Option<ClassSummary>,
    pub startup: Option<Startup>,
    /// Time until the index of `until` was READY, from the phase start.
    pub ready_after_secs: Option<f64>,
    /// recall@k per class.
    pub recall: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RampStep {
    pub rate: f64,
    pub p99_ms: f64,
    pub error_rate: f64,
    pub within_budget: bool,
}
