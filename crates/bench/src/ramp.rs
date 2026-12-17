//! The ramp search: raise the rate step by step until a step goes over budget, then bisect
//! between the last passing and the first failing rate until they are within 1%.

use crate::workload::Ramp;

/// How close the passing and failing rates must be before the search stops.
const PRECISION: f64 = 0.01;

/// The state of one ramp search.
#[derive(Debug, Clone)]
pub struct RampSearch {
    ramp: Ramp,
    passed: Option<f64>,
    failed: Option<f64>,
    next: Option<f64>,
}

impl RampSearch {
    pub fn new(ramp: Ramp) -> Self {
        Self {
            ramp,
            passed: None,
            failed: None,
            next: Some(ramp.from),
        }
    }

    /// The next rate to hold, or `None` when the search is over.
    pub fn next_rate(&self) -> Option<f64> {
        self.next
    }

    /// Records whether the step at `rate` stayed within budget.
    pub fn record(&mut self, rate: f64, within_budget: bool) {
        if within_budget {
            self.passed = Some(self.passed.map_or(rate, |p| p.max(rate)));
        } else {
            self.failed = Some(self.failed.map_or(rate, |f| f.min(rate)));
        }
        self.next = match (self.passed, self.failed) {
            (_, None) => Some(rate + self.ramp.step).filter(|r| *r <= self.ramp.to),
            (None, Some(_)) => None,
            (Some(lo), Some(hi)) if (hi - lo) <= lo * PRECISION => None,
            (Some(lo), Some(hi)) => {
                Some(((lo + hi) / 2.0).round().max(lo + 1.0)).filter(|m| *m < hi)
            }
        };
    }

    /// The highest rate within budget; `None` when even the first step failed.
    pub fn result(&self) -> Option<f64> {
        self.passed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(capacity: f64) -> (Option<f64>, usize) {
        let ramp = Ramp {
            from: 100.0,
            to: 5000.0,
            step: 100.0,
            step_sec: 60,
            budget_ms: 50.0,
        };
        let mut search = RampSearch::new(ramp);
        let mut steps = 0;
        while let Some(rate) = search.next_rate() {
            steps += 1;
            search.record(rate, rate <= capacity);
        }
        (search.result(), steps)
    }

    #[test]
    fn finds_the_capacity_within_one_percent() {
        let (result, _) = run(1234.0);
        let result = result.unwrap();
        assert!((1234.0 * 0.99..=1234.0).contains(&result), "{result}");
    }

    #[test]
    fn stops_at_the_top_when_nothing_fails() {
        assert_eq!(run(1e9), (Some(5000.0), 50));
    }

    #[test]
    fn reports_nothing_when_the_first_step_fails() {
        assert_eq!(run(50.0), (None, 1));
    }

    #[test]
    fn only_the_first_crossing_counts() {
        let ramp = Ramp {
            from: 100.0,
            to: 1000.0,
            step: 100.0,
            step_sec: 60,
            budget_ms: 50.0,
        };
        let mut search = RampSearch::new(ramp);
        // 300 fails, but 400 and above would pass: the search must not step past 300.
        while let Some(rate) = search.next_rate() {
            assert!(rate <= 300.0, "stepped to {rate}");
            search.record(rate, rate != 300.0);
        }
        assert!(search.result().unwrap() < 300.0);
    }
}
