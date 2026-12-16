//! Ground truth for recall: the exact top-k of every query vector and filter, from an unquantized
//! index on the reference image, computed once per dataset snapshot and workload.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use bson::{Bson, Document, doc};
use runner::mongot::Cleanup;
use sha2::{Digest, Sha256};

use crate::client::{Command, Query, QueryError};
use crate::datasets::Dataset;
use crate::environment::{self, BenchEnv};
use crate::generate::{Generator, Pools, Walks};
use crate::load::RecallHit;
use crate::prepare::{self, Manifest, PrepareError};
use crate::workload::{IndexType, Measure, QueryBody, Workload};

/// The exact top-k ids per class, by query vector index.
pub type GroundTruth = BTreeMap<String, Vec<Vec<Bson>>>;

/// The index the exact queries run on.
const TRUTH_INDEX: &str = "bench_truth";
/// How long the unquantized index may take to build.
const BUILD_TIMEOUT: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug, thiserror::Error)]
pub enum TruthError {
    #[error(transparent)]
    State(#[from] PrepareError),
    #[error(transparent)]
    Docker(#[from] runner::docker::DockerError),
    #[error(transparent)]
    Mongot(#[from] environment::MongotError),
    #[error(transparent)]
    Snapshot(#[from] environment::SnapshotError),
    #[error(transparent)]
    Index(#[from] environment::IndexError),
    #[error(transparent)]
    Fill(#[from] crate::generate::FillError),
    #[error("dataset {0} has no {1}")]
    Dataset(String, &'static str),
    #[error("exact query failed: {0}")]
    Query(#[from] QueryError),
}

/// The ground truth of `workload`, read from the state directory or computed on `image`.
/// Workloads without `recall` get none.
pub async fn ground_truth(
    env: &mut BenchEnv,
    state: &Path,
    workload: &Workload,
    dataset: &Dataset,
    base: &Manifest,
    pools: &Pools,
    image: &str,
) -> Result<Option<GroundTruth>, TruthError> {
    if !workload.measures(Measure::Recall) {
        return Ok(None);
    }
    let entries: Vec<(&String, &crate::query::QueryTemplate)> = workload
        .mixes
        .values()
        .flatten()
        .filter_map(|e| match &e.body {
            QueryBody::Vector(template) => Some((&e.class, template)),
            QueryBody::Search(_) => None,
        })
        .collect();
    let key = format!("{}|{image}|{entries:?}", base.key);
    let path = state.join(format!("truth-{}.json", short_hash(&key)));
    if path.exists() {
        return Ok(Some(prepare::read_json(&path)?));
    }
    let mut mongot = env.create_mongot("truth", image).await?;
    let result = compute(env, &mut mongot, dataset, base, pools, &entries).await;
    mongot.remove(Cleanup::RemoveAll).await?;
    let truth = result?;
    prepare::write_json(&path, &truth)?;
    Ok(Some(truth))
}

/// recall@k per class: the share of the exact top-k that each query returned, averaged.
pub fn recall(truth: &GroundTruth, hits: &[RecallHit]) -> BTreeMap<String, f64> {
    let mut sums: BTreeMap<String, (f64, u32)> = BTreeMap::new();
    for hit in hits {
        let Some(exact) = truth.get(&hit.class).and_then(|t| t.get(hit.vector)) else {
            continue;
        };
        if exact.is_empty() {
            continue;
        }
        let found = exact.iter().filter(|id| hit.ids.contains(id)).count();
        let share = f64::from(u32::try_from(found).unwrap_or(0))
            / f64::from(u32::try_from(exact.len()).unwrap_or(1));
        let entry = sums.entry(hit.class.clone()).or_default();
        entry.0 += share;
        entry.1 += 1;
    }
    sums.into_iter()
        .map(|(class, (sum, n))| (class, sum / f64::from(n.max(1))))
        .collect()
}

async fn compute(
    env: &mut BenchEnv,
    mongot: &mut runner::mongot::Mongot,
    dataset: &Dataset,
    base: &Manifest,
    pools: &Pools,
    entries: &[(&String, &crate::query::QueryTemplate)],
) -> Result<GroundTruth, TruthError> {
    env.restore_snapshot(&base.snapshot(), mongot).await?;
    let mut running = env.start_mongot(mongot, None).await?;
    let ns = dataset
        .target_ns
        .clone()
        .ok_or_else(|| TruthError::Dataset(base.dataset.clone(), "targetNs"))?;
    let target = env.target(&ns).await?;
    environment::create_index(
        &mut running.client,
        &target,
        TRUTH_INDEX,
        IndexType::VectorSearch,
        truth_definition(dataset, &base.dataset)?,
    )
    .await?;
    environment::wait_status(
        &mut running.client,
        &target,
        TRUTH_INDEX,
        "READY",
        BUILD_TIMEOUT,
    )
    .await?;
    let walks = Walks::default();
    let mut truth = GroundTruth::new();
    for (class, template) in entries {
        let mut generator = Generator::new(pools, dataset, &walks);
        let mut rng = crate::schedule::seed("ground-truth", 0, class);
        let mut per_vector = Vec::with_capacity(pools.vectors.len());
        for _ in 0..pools.vectors.len() {
            let mut fields = generator.document(template, &mut rng)?;
            fields.insert("index", TRUTH_INDEX);
            fields.insert("exact", true);
            fields.remove("numCandidates");
            let (query, batch) =
                Query::start(&mut running.client, &target, &Command::Vector { fields }).await?;
            per_vector.push(
                batch
                    .documents
                    .iter()
                    .filter_map(|d| d.get("_id").cloned())
                    .collect(),
            );
            query.finish(batch.cursor_id).await?;
        }
        truth.insert((*class).clone(), per_vector);
    }
    mongot.stop().await?;
    Ok(truth)
}

/// An unquantized vector index over the dataset's vector field, with its filter field.
fn truth_definition(dataset: &Dataset, id: &str) -> Result<Document, TruthError> {
    let missing = |what| TruthError::Dataset(id.to_owned(), what);
    let mut fields = vec![Bson::Document(doc! {
        "type": "vector",
        "path": dataset.vector_field.clone().ok_or_else(|| missing("vectorField"))?,
        "numDimensions": i64::from(dataset.dimensions.ok_or_else(|| missing("dimensions"))?),
        "similarity": dataset.similarity.clone().ok_or_else(|| missing("similarity"))?,
    })];
    if let Some(filter) = &dataset.filter_field {
        fields.push(Bson::Document(doc! { "type": "filter", "path": filter }));
    }
    Ok(doc! { "fields": fields })
}

fn short_hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
        .chars()
        .take(12)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_is_the_share_of_the_exact_top_k_found() {
        let ids = |v: &[i32]| v.iter().map(|i| Bson::Int32(*i)).collect::<Vec<_>>();
        let truth = GroundTruth::from([(
            "ann".to_owned(),
            vec![ids(&[1, 2, 3, 4]), ids(&[5, 6, 7, 8])],
        )]);
        let hits = vec![
            RecallHit {
                class: "ann".into(),
                vector: 0,
                ids: ids(&[1, 2, 9, 4]),
            },
            RecallHit {
                class: "ann".into(),
                vector: 1,
                ids: ids(&[5, 6, 7, 8]),
            },
        ];
        let recall = recall(&truth, &hits);
        assert!((recall["ann"] - 0.875).abs() < 1e-12);
    }
}
