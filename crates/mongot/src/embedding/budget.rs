//! The memory that batches of materialized views may hold while they are embedded
//! (`AutoEmbeddingMemoryBudget`, `EmbeddingIndexingWorkScheduler`). The reference counts in shares
//! of the JVM heap. A Rust process has no heap limit, so a share here is one of the memory that
//! the process may use: the limit of its container, or the memory of the host without one.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bson::Document;

use crate::config::{HeapPercent, MaterializedView};
use crate::definition::{AutoEmbed, EmbedQuantization};
use crate::models;

/// The share that disables a budget.
const UNLIMITED: i32 = 100;
const GLOBAL_PERCENT: i32 = 100;
const PER_BATCH_PERCENT: i32 = 50;

/// What all batches together, and one batch, may hold.
pub struct MemoryBudget {
    most: Option<u64>,
    used: AtomicU64,
    per_batch: Option<u64>,
}

/// Bytes of the budget that a batch holds until this is dropped.
pub struct Reserved {
    budget: Arc<MemoryBudget>,
    bytes: u64,
}

impl MemoryBudget {
    /// The budgets of `globalMemoryBudgetHeapPercent` and `perBatchMemoryBudgetHeapPercent`, as
    /// shares of `memory` bytes.
    pub fn new(view: &MaterializedView, memory: u64) -> Self {
        let share = |percent: &Option<HeapPercent>, default: i32| {
            let percent = percent.as_ref().map_or(default, |percent| percent.0);
            (percent < UNLIMITED).then(|| memory / 100 * u64::from(percent.unsigned_abs()))
        };
        Self {
            most: share(&view.global_memory_budget_heap_percent, GLOBAL_PERCENT),
            used: AtomicU64::new(0),
            per_batch: share(&view.per_batch_memory_budget_heap_percent, PER_BATCH_PERCENT),
        }
    }

    /// Reserves `bytes` for a batch; `None` when all batches together would hold more than the
    /// budget.
    pub fn reserve(self: &Arc<Self>, bytes: u64) -> Option<Reserved> {
        if let Some(most) = self.most {
            self.used
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| used.checked_add(bytes).filter(|total| *total <= most))
                .ok()?;
        }
        Some(Reserved { budget: self.clone(), bytes })
    }

    /// How many of a batch's `documents`, which hold `bytes`, are embedded and written at a time.
    /// A batch above the budget of one batch is divided into parts below it.
    pub fn part_size(&self, bytes: u64, documents: usize) -> usize {
        match self.per_batch {
            Some(most) if bytes > most && documents > 0 => {
                let per_document = bytes / documents as u64;
                usize::try_from(most / per_document.max(1)).unwrap_or(usize::MAX).clamp(1, documents)
            }
            _ => documents.max(1),
        }
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        if self.budget.most.is_some() {
            self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
        }
    }
}

/// The memory that embedding `documents` takes: the documents themselves, and the embeddings of
/// every field (`estimateBatchMemoryBytes`).
pub fn estimate<'a>(documents: impl Iterator<Item = &'a Document>, fields: &[AutoEmbed]) -> u64 {
    let embeddings: u64 = fields.iter().map(embedding_bytes).sum();
    documents.map(|document| bson::serialize_to_vec(document).map_or(0, |bytes| bytes.len() as u64) + embeddings).sum()
}

/// `VectorAutoEmbedQuantization.estimatedEmbeddingPayloadBytes`.
fn embedding_bytes(field: &AutoEmbed) -> u64 {
    let dimensions = u64::from(field.num_dimensions.as_ref().map_or(models::OUTPUT_DIMENSIONS, |dimensions| dimensions.0).unsigned_abs());
    match field.quantization.unwrap_or(EmbedQuantization::Float) {
        EmbedQuantization::Float | EmbedQuantization::Binary => dimensions * 4,
        EmbedQuantization::Scalar => dimensions,
        EmbedQuantization::BinaryNoRescore => dimensions / 8,
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;

    fn budget(global: Option<i32>, per_batch: Option<i32>) -> Arc<MemoryBudget> {
        let view = MaterializedView {
            global_memory_budget_heap_percent: global.map(HeapPercent),
            per_batch_memory_budget_heap_percent: per_batch.map(HeapPercent),
            ..MaterializedView::default()
        };
        Arc::new(MemoryBudget::new(&view, 1000))
    }

    #[rstest::rstest]
    #[case::unlimited_by_default(None, &[900, 900, 900], &[true, true, true])]
    #[case::a_share_of_the_memory(Some(50), &[300, 200, 1], &[true, true, false])]
    #[case::one_batch_above_it(Some(10), &[101], &[false])]
    fn batches_hold_no_more_than_the_global_budget(#[case] global: Option<i32>, #[case] batches: &[u64], #[case] expected: &[bool]) {
        let budget = budget(global, None);
        let reserved: Vec<Option<Reserved>> = batches.iter().map(|bytes| budget.reserve(*bytes)).collect();
        assert_eq!(reserved.iter().map(Option::is_some).collect::<Vec<_>>(), expected);
        drop(reserved);
        assert!(budget.reserve(budget.most.unwrap_or(0)).is_some(), "what a batch held is free again");
    }

    #[rstest::rstest]
    #[case::below_the_default_half(None, 400, 10, 10)]
    #[case::above_the_default_half(None, 600, 10, 8)]
    #[case::above_a_tenth(Some(10), 400, 10, 2)]
    #[case::one_document_above_it(Some(10), 400, 1, 1)]
    #[case::unlimited(Some(100), 100_000, 10, 10)]
    fn a_batch_above_its_budget_is_divided(
        #[case] per_batch: Option<i32>,
        #[case] bytes: u64,
        #[case] documents: usize,
        #[case] expected: usize,
    ) {
        assert_eq!(budget(None, per_batch).part_size(bytes, documents), expected);
    }

    #[test]
    fn a_document_counts_with_its_embeddings() {
        let field = |quantization| crate::embedding::stand_in::field("text", 256, quantization);
        let document = doc! {"text": "a"};
        let size = bson::serialize_to_vec(&document).unwrap().len() as u64;
        let fields = [field(EmbedQuantization::Float), field(EmbedQuantization::Scalar), field(EmbedQuantization::BinaryNoRescore)];
        assert_eq!(estimate([&document, &document].into_iter(), &fields), 2 * (size + 1024 + 256 + 32));
    }
}
