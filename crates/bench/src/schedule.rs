//! Open-loop arrivals: a Poisson process at a fixed rate with a seeded mix choice, identical for
//! both rounds of a pair.

use std::time::Duration;

use rand::distr::Distribution;
use rand::distr::weighted::WeightedIndex;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use sha2::{Digest, Sha256};

/// The seed of one stream: the workload id, the pair index and what the stream is for, so the
/// two rounds of a pair get the same stream and different pairs get different ones.
pub fn seed(workload: &str, pair: u32, stream: &str) -> ChaCha8Rng {
    let digest = Sha256::new()
        .chain_update(workload.as_bytes())
        .chain_update([0])
        .chain_update(pair.to_le_bytes())
        .chain_update([0])
        .chain_update(stream.as_bytes())
        .finalize();
    let mut seed = [0_u8; 32];
    seed.copy_from_slice(&digest);
    ChaCha8Rng::from_seed(seed)
}

/// One scheduled request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Arrival {
    /// The request's number in its phase, from 0.
    pub seq: u64,
    /// When to send it, from the phase start.
    pub at: Duration,
    /// The index of the mix entry.
    pub entry: usize,
}

/// The arrivals of one phase, in order.
pub struct Arrivals {
    rng: ChaCha8Rng,
    mean_gap_secs: f64,
    end: Duration,
    mix: Option<WeightedIndex<u32>>,
    now_secs: f64,
    seq: u64,
}

/// A schedule that cannot be made.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ScheduleError {
    #[error("the rate must be positive, not {0}")]
    Rate(f64),
    #[error("the mix weights must not all be zero")]
    Weights,
}

impl Arrivals {
    /// Arrivals at `rate` per second for `duration`, choosing among `weights`.
    pub fn new(
        rng: ChaCha8Rng,
        rate: f64,
        duration: Duration,
        weights: &[u32],
    ) -> Result<Self, ScheduleError> {
        if !(rate > 0.0 && rate.is_finite()) {
            return Err(ScheduleError::Rate(rate));
        }
        let mix = match weights {
            [] | [_] => None,
            many => Some(WeightedIndex::new(many).map_err(|_zero| ScheduleError::Weights)?),
        };
        if weights == [0] {
            return Err(ScheduleError::Weights);
        }
        Ok(Self {
            rng,
            mean_gap_secs: 1.0 / rate,
            end: duration,
            mix,
            now_secs: 0.0,
            seq: 0,
        })
    }
}

impl Iterator for Arrivals {
    type Item = Arrival;

    fn next(&mut self) -> Option<Arrival> {
        let u: f64 = self.rng.random();
        self.now_secs += -(1.0 - u).ln() * self.mean_gap_secs;
        let at = Duration::try_from_secs_f64(self.now_secs).ok()?;
        if at >= self.end {
            return None;
        }
        let entry = self.mix.as_ref().map_or(0, |m| m.sample(&mut self.rng));
        let arrival = Arrival {
            seq: self.seq,
            at,
            entry,
        };
        self.seq += 1;
        Some(arrival)
    }
}

/// Whether request `seq` is in the correctness sample. Chosen by sequence number, so both
/// binaries record the same requests.
pub fn sampled(seq: u64, fraction: f64) -> bool {
    let mut x = seq.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    let unit = f64::from(u32::try_from(x >> 32).unwrap_or(u32::MAX)) / f64::from(u32::MAX);
    unit < fraction
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrivals(pair: u32, rate: f64, secs: u64, weights: &[u32]) -> Vec<Arrival> {
        Arrivals::new(
            seed("w", pair, "p"),
            rate,
            Duration::from_secs(secs),
            weights,
        )
        .unwrap()
        .collect()
    }

    #[test]
    fn a_pair_gets_the_same_stream_and_pairs_differ() {
        assert_eq!(
            arrivals(0, 50.0, 10, &[1, 2]),
            arrivals(0, 50.0, 10, &[1, 2])
        );
        assert_ne!(
            arrivals(0, 50.0, 10, &[1, 2]),
            arrivals(1, 50.0, 10, &[1, 2])
        );
    }

    #[test]
    fn arrivals_average_the_rate_and_stay_in_the_phase() {
        let all = arrivals(0, 200.0, 100, &[1]);
        assert!(
            (19_000..21_000).contains(&all.len()),
            "{} arrivals",
            all.len()
        );
        assert!(all.windows(2).all(|w| w[0].at <= w[1].at));
        assert!(all.iter().all(|a| a.at < Duration::from_secs(100)));
        assert_eq!(
            all.last().unwrap().seq,
            u64::try_from(all.len()).unwrap() - 1
        );
    }

    #[test]
    fn mix_entries_follow_their_weights() {
        let all = arrivals(0, 1000.0, 10, &[1, 3]);
        let second = all.iter().filter(|a| a.entry == 1).count();
        let share = second as f64 / all.len() as f64;
        assert!((0.72..0.78).contains(&share), "share {share}");
    }

    #[test]
    fn rejects_rates_and_weights_it_cannot_use() {
        let rng = || seed("w", 0, "p");
        assert!(matches!(
            Arrivals::new(rng(), 0.0, Duration::from_secs(1), &[1]),
            Err(ScheduleError::Rate(_))
        ));
        assert!(matches!(
            Arrivals::new(rng(), 1.0, Duration::from_secs(1), &[0, 0]),
            Err(ScheduleError::Weights)
        ));
    }

    #[test]
    fn the_sample_is_about_the_fraction_and_fixed_by_sequence_number() {
        let picked: Vec<u64> = (0..100_000).filter(|s| sampled(*s, 0.01)).collect();
        assert!(
            (800..1200).contains(&picked.len()),
            "{} sampled",
            picked.len()
        );
        assert_eq!(
            picked,
            (0..100_000)
                .filter(|s| sampled(*s, 0.01))
                .collect::<Vec<_>>()
        );
        assert!(!(0..1000).any(|s| sampled(s, 0.0)));
    }
}
