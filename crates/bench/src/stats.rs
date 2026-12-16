//! The pass rules of chapter 18: a paired statistic per gated cell, its 95% interval, and the
//! comparison against the allowed loss.

use serde::Serialize;

/// Which way a measure improves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Direction {
    /// Latency, times, memory: the ratio `B / A` should stay low.
    LowerIsBetter,
    /// Throughput: the ratio `B / A` should stay high.
    HigherIsBetter,
    /// recall@k: the difference `B - A` should stay high.
    Difference,
}

/// A gated cell's rule: its direction and its allowed loss.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Rule {
    pub direction: Direction,
    /// 0.05 for 5%, or an absolute difference for recall.
    pub limit: f64,
}

/// The estimate and 95% interval of a paired statistic.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Interval {
    /// The geometric mean of the ratios, or the mean of the differences.
    pub estimate: f64,
    pub lo: f64,
    pub hi: f64,
}

/// The rounds of a cell cannot be compared.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum StatsError {
    #[error("{a} rounds of A and {b} of B; the pairs must match")]
    Unpaired { a: usize, b: usize },
    #[error("{0} pairs; an interval needs at least 2")]
    TooFewPairs(usize),
    #[error("a ratio needs positive values, got {0}")]
    NotPositive(f64),
}

/// The gated cells of chapter 18 and their allowed loss.
pub mod rules {
    use super::{Direction, Rule};

    /// p50 and p99 per (fixed-rate phase, query class).
    pub const LATENCY: Rule = Rule {
        direction: Direction::LowerIsBetter,
        limit: 0.05,
    };
    /// p99.9 per fixed-rate phase over all classes.
    pub const LATENCY_P999: Rule = Rule {
        direction: Direction::LowerIsBetter,
        limit: 0.10,
    };
    /// Highest rate within budget, per ramp phase.
    pub const THROUGHPUT: Rule = Rule {
        direction: Direction::HigherIsBetter,
        limit: 0.05,
    };
    /// recall@k per (phase, query class).
    pub const RECALL: Rule = Rule {
        direction: Direction::Difference,
        limit: 0.005,
    };
    /// Wall time to READY.
    pub const SYNC_TIME: Rule = Rule {
        direction: Direction::LowerIsBetter,
        limit: 0.05,
    };
    /// p99 time until searchable, per phase.
    pub const VISIBILITY: Rule = Rule {
        direction: Direction::LowerIsBetter,
        limit: 0.10,
    };
    /// Peak resident memory, per workload.
    pub const MEMORY: Rule = Rule {
        direction: Direction::LowerIsBetter,
        limit: 0.10,
    };
    /// Time to READY, per phase.
    pub const STARTUP: Rule = Rule {
        direction: Direction::LowerIsBetter,
        limit: 0.05,
    };
}

impl Rule {
    /// The cell's interval for rounds `a[i]` and `b[i]` of pair `i`.
    pub fn interval(self, a: &[f64], b: &[f64]) -> Result<Interval, StatsError> {
        match self.direction {
            Direction::LowerIsBetter | Direction::HigherIsBetter => ratio_interval(a, b),
            Direction::Difference => difference_interval(a, b),
        }
    }

    /// Whether the candidate B passes against A.
    pub fn passes(self, interval: Interval) -> bool {
        match self.direction {
            Direction::LowerIsBetter => interval.hi <= 1.0 + self.limit,
            Direction::HigherIsBetter => interval.lo >= 1.0 - self.limit,
            Direction::Difference => interval.lo >= -self.limit,
        }
    }

    /// Whether an A/A interval lies within half the limit on both sides, which makes the
    /// environment quiet enough for a comparison.
    pub fn quiet(self, interval: Interval) -> bool {
        let half = self.limit / 2.0;
        match self.direction {
            Direction::LowerIsBetter | Direction::HigherIsBetter => {
                interval.lo >= 1.0 - half && interval.hi <= 1.0 + half
            }
            Direction::Difference => interval.lo >= -half && interval.hi <= half,
        }
    }
}

/// The geometric mean of `b[i] / a[i]` with a t interval on the logs.
fn ratio_interval(a: &[f64], b: &[f64]) -> Result<Interval, StatsError> {
    let logs = paired(a, b, |x, y| {
        if x > 0.0 && y > 0.0 {
            Ok((y / x).ln())
        } else {
            Err(StatsError::NotPositive(x.min(y)))
        }
    })?;
    let (mean, half) = t_interval(&logs)?;
    Ok(Interval {
        estimate: mean.exp(),
        lo: (mean - half).exp(),
        hi: (mean + half).exp(),
    })
}

/// The mean of `b[i] - a[i]` with a t interval.
fn difference_interval(a: &[f64], b: &[f64]) -> Result<Interval, StatsError> {
    let differences = paired(a, b, |x, y| Ok(y - x))?;
    let (mean, half) = t_interval(&differences)?;
    Ok(Interval {
        estimate: mean,
        lo: mean - half,
        hi: mean + half,
    })
}

fn paired(
    a: &[f64],
    b: &[f64],
    f: impl Fn(f64, f64) -> Result<f64, StatsError>,
) -> Result<Vec<f64>, StatsError> {
    if a.len() != b.len() {
        return Err(StatsError::Unpaired {
            a: a.len(),
            b: b.len(),
        });
    }
    a.iter().zip(b).map(|(x, y)| f(*x, *y)).collect()
}

/// The mean and the half width of its 95% t interval.
fn t_interval(values: &[f64]) -> Result<(f64, f64), StatsError> {
    let n = values.len();
    if n < 2 {
        return Err(StatsError::TooFewPairs(n));
    }
    let count = f64::from(u32::try_from(n).map_err(|_overflow| StatsError::TooFewPairs(n))?);
    let mean = values.iter().sum::<f64>() / count;
    let variance = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (count - 1.0);
    Ok((mean, t_975(n - 1) * (variance / count).sqrt()))
}

/// The 0.975 quantile of Student's t with `df` degrees of freedom. Between table rows it takes
/// the row below, which is the wider interval.
fn t_975(df: usize) -> f64 {
    const SMALL: [f64; 30] = [
        12.706, 4.303, 3.182, 2.776, 2.571, 2.447, 2.365, 2.306, 2.262, 2.228, 2.201, 2.179, 2.160,
        2.145, 2.131, 2.120, 2.110, 2.101, 2.093, 2.086, 2.080, 2.074, 2.069, 2.064, 2.060, 2.056,
        2.052, 2.048, 2.045, 2.042,
    ];
    const LARGE: [(usize, f64); 3] = [(40, 2.021), (60, 2.000), (120, 1.980)];
    if let Some(t) = df.checked_sub(1).and_then(|i| SMALL.get(i)) {
        return *t;
    }
    LARGE
        .iter()
        .rev()
        .find(|(rows, _)| df >= *rows)
        .map_or(SMALL[29], |(_, t)| *t)
        .min(if df >= 1000 { 1.962 } else { f64::MAX })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn identical_rounds_give_a_ratio_of_one_with_no_width() {
        let a = [10.0, 11.0, 12.0, 13.0, 14.0];
        let interval = rules::LATENCY.interval(&a, &a).unwrap();
        assert!(
            close(interval.estimate, 1.0) && close(interval.lo, 1.0) && close(interval.hi, 1.0)
        );
    }

    #[test]
    fn the_ratio_is_the_geometric_mean_with_a_t_interval_on_the_logs() {
        let a = [1.0, 1.0, 1.0, 1.0, 1.0];
        let b = [1.02, 1.04, 1.03, 1.05, 1.01];
        let interval = rules::LATENCY.interval(&a, &b).unwrap();
        let logs: Vec<f64> = b.iter().map(|x: &f64| x.ln()).collect();
        let mean = logs.iter().sum::<f64>() / 5.0;
        let sd = (logs.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / 4.0).sqrt();
        let half = 2.776 * sd / 5.0_f64.sqrt();
        assert!(close(interval.estimate, mean.exp()));
        assert!(close(interval.lo, (mean - half).exp()));
        assert!(close(interval.hi, (mean + half).exp()));
    }

    #[rstest]
    #[case(rules::LATENCY, Interval { estimate: 1.03, lo: 1.01, hi: 1.05 }, true)]
    #[case(rules::LATENCY, Interval { estimate: 1.03, lo: 1.01, hi: 1.051 }, false)]
    #[case(rules::THROUGHPUT, Interval { estimate: 0.97, lo: 0.95, hi: 0.99 }, true)]
    #[case(rules::THROUGHPUT, Interval { estimate: 0.97, lo: 0.949, hi: 0.99 }, false)]
    #[case(rules::RECALL, Interval { estimate: -0.002, lo: -0.005, hi: 0.001 }, true)]
    #[case(rules::RECALL, Interval { estimate: -0.002, lo: -0.0051, hi: 0.001 }, false)]
    fn passes_on_the_side_of_the_loss(
        #[case] rule: Rule,
        #[case] interval: Interval,
        #[case] passes: bool,
    ) {
        assert_eq!(rule.passes(interval), passes);
    }

    #[rstest]
    #[case(rules::LATENCY, Interval { estimate: 1.0, lo: 0.975, hi: 1.025 }, true)]
    #[case(rules::LATENCY, Interval { estimate: 1.0, lo: 0.974, hi: 1.01 }, false)]
    #[case(rules::LATENCY_P999, Interval { estimate: 1.0, lo: 0.96, hi: 1.05 }, true)]
    #[case(rules::RECALL, Interval { estimate: 0.0, lo: -0.0025, hi: 0.0026 }, false)]
    fn a_a_needs_half_the_limit_on_both_sides(
        #[case] rule: Rule,
        #[case] interval: Interval,
        #[case] quiet: bool,
    ) {
        assert_eq!(rule.quiet(interval), quiet);
    }

    #[rstest]
    #[case(&[1.0], &[1.0], StatsError::TooFewPairs(1))]
    #[case(&[1.0, 2.0], &[1.0], StatsError::Unpaired { a: 2, b: 1 })]
    #[case(&[1.0, 0.0], &[1.0, 1.0], StatsError::NotPositive(0.0))]
    fn rejects_rounds_it_cannot_compare(
        #[case] a: &[f64],
        #[case] b: &[f64],
        #[case] error: StatsError,
    ) {
        assert_eq!(rules::LATENCY.interval(a, b), Err(error));
    }

    #[rstest]
    #[case(4, 2.776)]
    #[case(30, 2.042)]
    #[case(45, 2.021)]
    #[case(500, 1.980)]
    fn t_quantiles_come_from_the_table(#[case] df: usize, #[case] t: f64) {
        assert!(close(t_975(df), t));
    }
}
