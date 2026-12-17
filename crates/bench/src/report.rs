//! The gated cells of a workload, their intervals and verdicts, and the report that shows them.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::recorder::{ALL_CLASSES, ClassSummary, to_f64};
use crate::results::{RoundResult, Side};
use crate::stats::{Interval, Rule, rules};
use crate::workload::{Measure, Phase, Workload};

/// Appends one formatted line.
macro_rules! line {
    ($out:expr, $($arg:tt)*) => {{
        $out.push_str(&format!($($arg)*));
        $out.push('\n');
    }};
}

/// Errors above this fraction in a fixed-rate phase fail the candidate.
const ERROR_LIMIT: f64 = 0.001;

/// What the comparison is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    /// The candidate against the reference: a cell passes within its limit.
    Compare,
    /// The reference against itself: a cell must lie within half its limit.
    AaTest,
}

/// One gated cell.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cell {
    pub name: String,
    pub rule: Rule,
    pub a: Vec<f64>,
    pub b: Vec<f64>,
    pub interval: Option<Interval>,
    pub passed: bool,
    pub note: Option<String>,
}

/// The verdict on one workload.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkloadReport {
    pub workload: String,
    pub mode: Mode,
    pub gated: bool,
    pub cells: Vec<Cell>,
    /// Error rates above 0.1% in fixed-rate phases, per side.
    pub error_findings: Vec<String>,
    pub mismatches: usize,
    pub passed: bool,
    /// For A/A: a reference error rate above the limit makes the session invalid.
    pub valid: bool,
}

/// Computes every gated cell of a workload from its rounds.
pub fn workload_report(
    workload: &Workload,
    rounds: &[RoundResult],
    mismatches: usize,
    mode: Mode,
) -> WorkloadReport {
    let mut builder = Cells::new(rounds);
    for phase in &workload.phases {
        match phase {
            Phase::Fixed { name, load, .. } => {
                if workload.measures(Measure::Latency) && load.queries.is_some() {
                    builder.latency(name);
                }
                if workload.measures(Measure::Visibility) && load.probe.is_some() {
                    builder.add(&format!("{name}/visibility p99"), rules::VISIBILITY, |r| {
                        r.phases
                            .get(name)?
                            .visibility
                            .as_ref()
                            .map(|v| to_f64(v.p99_us))
                    });
                }
                if workload.measures(Measure::Recall) {
                    builder.recall(name);
                }
            }
            Phase::Ramp { name, .. } => {
                if workload.measures(Measure::Throughput) {
                    builder.add(&format!("{name}/max rate"), rules::THROUGHPUT, |r| {
                        r.phases.get(name)?.max_rate
                    });
                }
            }
            Phase::Action { name, .. } => {
                if workload.measures(Measure::Startup) {
                    builder.add(&format!("{name}/time to READY"), rules::STARTUP, |r| {
                        r.phases.get(name)?.startup.map(|s| s.ready_secs)
                    });
                }
            }
        }
    }
    if workload.measures(Measure::SyncTime) {
        builder.add("sync time", rules::SYNC_TIME, |r| r.sync_time_secs);
    }
    if workload.measures(Measure::Resources) {
        builder.add("peak memory (anon)", rules::MEMORY, |r| {
            r.resources.as_ref().map(|m| to_f64(m.peak_anon_bytes))
        });
    }
    let error_findings = error_findings(workload, rounds);
    let reference_noisy = error_findings.iter().any(|f| f.starts_with("A "));
    let candidate_errors = error_findings.iter().any(|f| f.starts_with("B "));
    let cells: Vec<Cell> = builder
        .cells
        .into_iter()
        .map(|mut cell| {
            cell.passed = match (cell.interval, mode) {
                (Some(i), Mode::Compare) => cell.rule.passes(i),
                (Some(i), Mode::AaTest) => cell.rule.quiet(i),
                (None, Mode::Compare | Mode::AaTest) => false,
            };
            cell
        })
        .collect();
    let passed = cells.iter().all(|c| c.passed) && !candidate_errors && mismatches == 0;
    WorkloadReport {
        workload: workload.id.clone(),
        mode,
        gated: workload.is_gated(),
        cells,
        error_findings,
        mismatches,
        passed,
        valid: !reference_noisy,
    }
}

/// Renders reports as Markdown.
pub fn markdown(reports: &[WorkloadReport], header: &str) -> String {
    let mut out = String::new();
    line!(out, "{header}\n");
    for report in reports {
        let verdict = match (report.passed, report.gated) {
            (_, false) => "reported, not gated",
            (true, true) => "pass",
            (false, true) => "FAIL",
        };
        line!(out, "## {} ({verdict})\n", report.workload);
        if !report.valid {
            line!(
                out,
                "Session not valid: the reference itself is above 0.1% errors.\n"
            );
        }
        for finding in &report.error_findings {
            line!(out, "- {finding}");
        }
        if report.mismatches > 0 {
            line!(
                out,
                "- {} sampled replies differ between A and B",
                report.mismatches
            );
        }
        line!(
            out,
            "\n| Cell | A (geo mean) | B (geo mean) | Estimate | 95% interval | Limit | Result |"
        );
        line!(out, "|---|---:|---:|---:|---|---:|---|");
        for cell in &report.cells {
            let (estimate, interval) =
                cell.interval
                    .map_or(("n/a".to_owned(), "n/a".to_owned()), |i| {
                        (
                            format!("{:.4}", i.estimate),
                            format!("[{:.4}, {:.4}]", i.lo, i.hi),
                        )
                    });
            line!(
                out,
                "| {} | {} | {} | {estimate} | {interval} | {} | {}{} |",
                cell.name,
                summary(&cell.a),
                summary(&cell.b),
                cell.rule.limit,
                if cell.passed { "pass" } else { "FAIL" },
                cell.note
                    .as_ref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default(),
            );
        }
        out.push('\n');
    }
    out
}

/// Builds cells from the rounds, pairing A and B by pair index.
struct Cells<'r> {
    pairs: Vec<(&'r RoundResult, &'r RoundResult)>,
    cells: Vec<Cell>,
}

impl<'r> Cells<'r> {
    fn new(rounds: &'r [RoundResult]) -> Self {
        let mut by_pair: BTreeMap<u32, (Option<&RoundResult>, Option<&RoundResult>)> =
            BTreeMap::new();
        for round in rounds {
            let entry = by_pair.entry(round.pair).or_default();
            match round.side {
                Side::A => entry.0 = Some(round),
                Side::B => entry.1 = Some(round),
            }
        }
        let pairs = by_pair
            .into_values()
            .filter_map(|(a, b)| Some((a?, b?)))
            .collect();
        Self {
            pairs,
            cells: Vec::new(),
        }
    }

    fn add(&mut self, name: &str, rule: Rule, value: impl Fn(&RoundResult) -> Option<f64>) {
        let mut a = Vec::new();
        let mut b = Vec::new();
        let mut missing = 0;
        for (ra, rb) in &self.pairs {
            match (value(ra), value(rb)) {
                (Some(x), Some(y)) => {
                    a.push(x);
                    b.push(y);
                }
                _missing => missing += 1,
            }
        }
        let (interval, note) = match rule.interval(&a, &b) {
            Ok(i) => (Some(i), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let note =
            note.or_else(|| (missing > 0).then(|| format!("{missing} pairs without a value")));
        self.cells.push(Cell {
            name: name.to_owned(),
            rule,
            a,
            b,
            interval,
            passed: false,
            note,
        });
    }

    /// p50 and p99 per class, and p99.9 over all classes.
    fn latency(&mut self, phase: &str) {
        let classes: Vec<String> = self
            .pairs
            .first()
            .and_then(|(a, _)| a.phases.get(phase))
            .map(|p| p.classes.keys().cloned().collect())
            .unwrap_or_default();
        for class in classes
            .iter()
            .filter(|c| *c != ALL_CLASSES && !c.ends_with(".getMore"))
        {
            let pick = |f: fn(&ClassSummary) -> u64| {
                move |r: &RoundResult| {
                    r.phases
                        .get(phase)?
                        .classes
                        .get(class)
                        .map(|s| to_f64(f(s)))
                }
            };
            self.add(
                &format!("{phase}/{class} p50"),
                rules::LATENCY,
                pick(|s| s.p50_us),
            );
            self.add(
                &format!("{phase}/{class} p99"),
                rules::LATENCY,
                pick(|s| s.p99_us),
            );
        }
        self.add(&format!("{phase}/all p99.9"), rules::LATENCY_P999, |r| {
            r.phases
                .get(phase)?
                .classes
                .get(ALL_CLASSES)
                .map(|s| to_f64(s.p999_us))
        });
    }

    fn recall(&mut self, phase: &str) {
        let classes: Vec<String> = self
            .pairs
            .first()
            .and_then(|(a, _)| a.phases.get(phase))
            .map(|p| p.recall.keys().cloned().collect())
            .unwrap_or_default();
        for class in &classes {
            self.add(&format!("{phase}/{class} recall"), rules::RECALL, |r| {
                r.phases.get(phase)?.recall.get(class).copied()
            });
        }
    }
}

fn error_findings(workload: &Workload, rounds: &[RoundResult]) -> Vec<String> {
    let mut findings = Vec::new();
    for phase in &workload.phases {
        let Phase::Fixed { name, .. } = phase else {
            continue;
        };
        for round in rounds {
            let rate = round
                .phases
                .get(name)
                .and_then(|p| p.classes.get(ALL_CLASSES))
                .map_or(0.0, ClassSummary::error_rate);
            if rate > ERROR_LIMIT {
                findings.push(format!(
                    "{:?} pair {} phase {name}: {:.3}% errors",
                    round.side,
                    round.pair,
                    rate * 100.0
                ));
            }
        }
    }
    findings
}

fn summary(values: &[f64]) -> String {
    if values.is_empty() || values.iter().any(|v| *v <= 0.0) {
        return "n/a".to_owned();
    }
    let logs: f64 = values.iter().map(|v| v.ln()).sum();
    let n = to_f64(u64::try_from(values.len()).unwrap_or(1));
    format!("{:.1}", (logs / n).exp())
}
