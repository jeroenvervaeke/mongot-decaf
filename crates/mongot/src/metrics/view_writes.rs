//! How the updates of the source of a materialized view are written to it
//! (`PartialEmbedMetricCounters`, `ViewFieldDependenciesMetricCounters`).

use std::sync::{Arc, OnceLock};

use heck::ToSnakeCase;

use super::replication::Phase;
use super::{Counter, counter};
use crate::embedding::dependencies::ViewDecision;
use crate::embedding::partial::{Fallback, Write};

/// The types of index with a materialized view.
const AUTO_EMBEDDING_TYPES: [&str; 2] = ["search_auto_embedding", "vector_search_auto_embedding"];

/// What the updates of one type of index count in one phase.
pub struct ViewWrites {
    applied: Arc<Counter>,
    filter_only: Arc<Counter>,
    view_filter_only: Arc<Counter>,
    fallbacks: Vec<(Fallback, Arc<Counter>)>,
    decisions: Vec<(ViewDecision, Arc<Counter>)>,
    unbounded: Arc<Counter>,
}

/// The meters of the writes to one materialized view, made for a phase when it first runs.
pub struct PhaseWrites {
    index_type: &'static str,
    initial_sync: OnceLock<ViewWrites>,
    steady_state: OnceLock<ViewWrites>,
}

/// Shows the meters of the steady state for every type of index from the start, as the
/// reference's `SyncChangeStreamDispatcher` does.
pub fn register() {
    AUTO_EMBEDDING_TYPES.iter().for_each(|index_type| drop(ViewWrites::new(Phase::SteadyState, index_type)));
}

impl PhaseWrites {
    pub fn new(index_type: &'static str) -> Self {
        Self { index_type, initial_sync: OnceLock::new(), steady_state: OnceLock::new() }
    }

    /// The meters of `phase`.
    pub fn of(&self, phase: Phase) -> &ViewWrites {
        let meters = match phase {
            Phase::InitialSync => &self.initial_sync,
            Phase::SteadyState => &self.steady_state,
        };
        meters.get_or_init(|| ViewWrites::new(phase, self.index_type))
    }
}

impl ViewWrites {
    pub fn new(phase: Phase, index_type: &str) -> Self {
        let prefix = match phase {
            Phase::SteadyState => "indexing.steadyStateChangeStream",
            Phase::InitialSync => "initialSyncManager",
        };
        let tags = [("Scope", "replication"), ("indexType", index_type)];
        let named = |name: &str, extra: &[(&str, &str)]| counter(&format!("{prefix}.{name}"), &[&tags[..], extra].concat());
        let label = |reason: &dyn std::fmt::Debug| format!("{reason:?}").to_snake_case();
        for element in ["uuid", "vector"] {
            drop(named("mvWritesWithDuplicatedArrayElementsEstimate", &[("elementType", element), ("sampleModulus", "1")]));
        }
        drop(named("viewFieldDependenciesDerivationFallback", &[("reason", "exception")]));
        let decision = |decision: ViewDecision| {
            let result = if decision == ViewDecision::None { "partial" } else { "full" };
            (decision, named("viewFieldDependenciesDecision", &[("result", result), ("reason", &label(&decision))]))
        };
        Self {
            applied: named("partialEmbedApplied", &[]),
            filter_only: named("filterOnlyPartialApplied", &[]),
            view_filter_only: named("viewFilterOnlyPartialApplied", &[]),
            fallbacks: Fallback::ALL.map(|reason| (reason, named("partialEmbedFallback", &[("reason", &label(&reason))]))).into(),
            decisions: ViewDecision::ALL.map(decision).into(),
            unbounded: named("viewFieldDependenciesDerivationFallback", &[("reason", "unsupported_shape")]),
        }
    }

    /// An update or a replace was written as `write`, to the view of an index on a view when
    /// `on_view`.
    pub fn written(&self, write: &Write, on_view: bool) {
        let (counted, decision) = match write {
            Write::Partial(paths) if !paths.is_empty() => (Some(&self.applied), on_view.then_some(ViewDecision::None)),
            Write::Partial(_) if on_view => (Some(&self.view_filter_only), Some(ViewDecision::None)),
            Write::Partial(_) => (Some(&self.filter_only), None),
            Write::Full { fallback, view } => {
                let fallback = self.fallbacks.iter().find(|(reason, _)| Some(*reason) == *fallback).map(|(_, counter)| counter);
                (fallback, *view)
            }
        };
        counted
            .into_iter()
            .chain(self.decisions.iter().filter(|(other, _)| Some(*other) == decision).map(|(_, counter)| counter))
            .for_each(|counter| counter.inc());
    }

    /// The stages of the view of the index cannot be followed. Counted once per run of a phase.
    pub fn unbounded_view(&self) {
        self.unbounded.inc();
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::an_embedded_text(Write::Partial(vec!["plot".into()]), false, "partialEmbedApplied_total{Scope=\"replication\",indexType=\"w1\"}")]
    #[case::a_filter(Write::Partial(Vec::new()), false, "filterOnlyPartialApplied_total{Scope=\"replication\",indexType=\"w2\"}")]
    #[case::a_filter_on_a_view(
        Write::Partial(Vec::new()),
        true,
        "viewFilterOnlyPartialApplied_total{Scope=\"replication\",indexType=\"w3\"}"
    )]
    #[case::a_set_on_a_view(
        Write::Partial(Vec::new()),
        true,
        "viewFieldDependenciesDecision_total{Scope=\"replication\",indexType=\"w4\",reason=\"none\",result=\"partial\"}"
    )]
    #[case::a_fallback(Write::Full { fallback: Some(Fallback::EmptyNewValue), view: None }, false, "partialEmbedFallback_total{Scope=\"replication\",indexType=\"w5\",reason=\"empty_new_value\"}")]
    #[case::a_view_decision(Write::Full { fallback: None, view: Some(ViewDecision::TriggerHit) }, true, "viewFieldDependenciesDecision_total{Scope=\"replication\",indexType=\"w6\",reason=\"trigger_hit\",result=\"full\"}")]
    fn a_write_counts_what_the_reference_counts(#[case] write: Write, #[case] on_view: bool, #[case] expected: &str) {
        let index_type = expected.split("indexType=\"").nth(1).and_then(|rest| rest.split('"').next()).unwrap();
        ViewWrites::new(Phase::InitialSync, index_type).written(&write, on_view);
        let shown = crate::metrics::render();
        assert!(shown.contains(&format!("mongot_initialSyncManager_{expected} 1.0")), "{expected} in\n{shown}");
    }

    #[test]
    fn every_reason_shows_from_the_start() {
        ViewWrites::new(Phase::SteadyState, "w7");
        let shown = crate::metrics::render();
        let lines = shown.lines().filter(|line| line.contains("indexType=\"w7\"") && line.ends_with(" 0.0"));
        assert_eq!(lines.count(), 3 + 16 + 10 + 2 + 2);
    }
}
