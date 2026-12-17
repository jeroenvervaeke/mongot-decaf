//! Runs a workload on two images in alternating pairs of rounds (A then B, then B then A) and
//! compares the sampled replies of each pair.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::correctness::{self, Mismatch, Sample};
use crate::dataset::held_out::HeldOut;
use crate::dataset::named::HELD_OUT_DB;
use crate::dataset::synthetic::Synthetic;
use crate::datasets::Dataset;
use crate::environment::{BenchEnv, Snapshot};
use crate::generate::Pools;
use crate::ground_truth::GroundTruth;
use crate::load::WriteSource;
use crate::prepare::{self, PrepareError};
use crate::results::{RoundResult, Side};
use crate::round::{self, RoundError, RoundPlan};
use crate::workload::Workload;

/// The two images and the snapshot each starts from.
pub struct Sides<'a> {
    pub a: (&'a str, Snapshot),
    pub b: (&'a str, Snapshot),
}

/// One request whose replies differ between the binaries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MismatchReport {
    pub pair: u32,
    pub seq: u64,
    pub class: String,
    pub mismatch: String,
}

#[derive(Debug, thiserror::Error)]
pub enum CompareError {
    #[error("pair {pair}, side {side:?}: {source}")]
    Round {
        pair: u32,
        side: Side,
        source: RoundError,
    },
    #[error(transparent)]
    State(#[from] PrepareError),
    #[error(transparent)]
    Vocabulary(#[from] crate::dataset::synthetic::VocabularyError),
    #[error("cannot read the held-out rows: {0}")]
    HeldOut(String),
}

/// Runs `pairs` pairs and writes each round to `out/<workload>/pair-<i>-<side>.json`. Pairs that
/// already have both files are read instead of run again.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a separate input of a session"
)]
pub async fn run_pairs(
    env: &mut BenchEnv,
    workload: &Workload,
    dataset: &Dataset,
    pools: &Pools,
    documents: u64,
    sides: &Sides<'_>,
    truth: Option<&GroundTruth>,
    pairs: u32,
    out: &Path,
) -> Result<(Vec<RoundResult>, Vec<MismatchReport>), CompareError> {
    let dir = out.join(&workload.id);
    let mut rounds = Vec::new();
    let mut mismatches = Vec::new();
    for pair in 0..pairs {
        let order = if pair % 2 == 0 {
            [Side::A, Side::B]
        } else {
            [Side::B, Side::A]
        };
        let mut results = BTreeMap::new();
        for side in order {
            let path = dir.join(format!("pair-{pair}-{side:?}.json"));
            let result = if path.exists() {
                prepare::read_json(&path)?
            } else {
                let (image, snapshot) = match side {
                    Side::A => &sides.a,
                    Side::B => &sides.b,
                };
                let mut writes = write_source(env, workload, dataset, pair).await?;
                tracing::info!(workload = %workload.id, pair, ?side, "round");
                let plan = RoundPlan {
                    workload,
                    dataset,
                    pools,
                    pair,
                    side,
                    image,
                    snapshot,
                    truth,
                    documents,
                    writes: writes.as_mut(),
                };
                let result = round::run_round(env, plan)
                    .await
                    .map_err(|source| CompareError::Round { pair, side, source })?;
                prepare::write_json(&path, &result)?;
                result
            };
            results.insert(side, result);
        }
        if let (Some(a), Some(b)) = (results.get(&Side::A), results.get(&Side::B)) {
            mismatches.extend(compare_samples(pair, &a.samples, &b.samples));
        }
        rounds.extend(results.into_values());
    }
    prepare::write_json(&dir.join("mismatches.json"), &mismatches)?;
    Ok((rounds, mismatches))
}

/// Held-out rows for a loaded dataset that has them; generated documents otherwise. Each pair
/// gets its own stream, the same for both of its rounds.
async fn write_source(
    env: &BenchEnv,
    workload: &Workload,
    dataset: &Dataset,
    pair: u32,
) -> Result<Box<dyn WriteSource>, CompareError> {
    if dataset.held_out.is_some() {
        let (_, collection) = workload
            .index
            .ns
            .split_once('.')
            .unwrap_or(("", &workload.index.ns));
        let client = env
            .replset()
            .primary_client()
            .await
            .map_err(|e| CompareError::HeldOut(e.to_string()))?;
        let rows = client.database(HELD_OUT_DB).collection(collection);
        let field = dataset
            .pools
            .text
            .clone()
            .unwrap_or_else(|| "body".to_owned());
        let held_out = HeldOut::read(&rows, &field)
            .await
            .map_err(|e| CompareError::HeldOut(e.to_string()))?;
        if !held_out.is_empty() {
            return Ok(Box::new(held_out));
        }
    }
    let seed = dataset.seed.unwrap_or(0) ^ (u64::from(pair + 1) << 32);
    Ok(Box::new(Synthetic::new(seed)?))
}

fn compare_samples(pair: u32, a: &[Sample], b: &[Sample]) -> Vec<MismatchReport> {
    let by_seq: BTreeMap<(&str, u64), &Sample> =
        b.iter().map(|s| ((s.class.as_str(), s.seq), s)).collect();
    a.iter()
        .filter_map(|sa| {
            let sb = by_seq.get(&(sa.class.as_str(), sa.seq))?;
            correctness::compare(sa, sb)
                .err()
                .map(|m: Mismatch| MismatchReport {
                    pair,
                    seq: sa.seq,
                    class: sa.class.clone(),
                    mismatch: m.to_string(),
                })
        })
        .collect()
}
