//! Latency and metric statistics recorder.
//!
//! Failed or invalid operations are recorded separately and NEVER included in
//! latency percentiles, means, or throughput calculations.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Minimum number of successful samples for p99 to be considered reliable.
pub const MIN_SAMPLES_FOR_P99: usize = 100;

/// Minimum number of successful samples for p95 to be distinct from max.
pub const MIN_SAMPLES_FOR_P95: usize = 20;

/// Records successful timing samples and explicit failure reasons separately.
#[derive(Debug, Default, Clone)]
pub struct Recorder {
    samples: Vec<Duration>,
    errors: Vec<String>,
}

impl Recorder {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            samples: Vec::with_capacity(n),
            errors: Vec::new(),
        }
    }

    /// Records one successful timed operation.
    pub fn record(&mut self, elapsed: Duration) {
        self.samples.push(elapsed);
    }

    /// Records a failed or incorrect operation. Its duration is never added to
    /// timing statistics.
    pub fn fail(&mut self, reason: String) {
        self.errors.push(reason);
    }

    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    pub fn samples_us(&self) -> Vec<f64> {
        self.samples.iter().map(|d| d.as_secs_f64() * 1e6).collect()
    }

    pub fn summary(&self) -> Summary {
        Summary::from_samples(&self.samples, self.errors.len())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub samples: usize,
    pub errors: usize,
    pub min_us: f64,
    pub mean_us: f64,
    pub stdev_us: f64,
    pub p50_us: f64,
    pub p95_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
    /// Successful operations per second of summed operation time
    /// (sequential, single client).
    pub ops_per_sec: f64,
    pub p95_reliable: bool,
    pub p99_reliable: bool,
}

impl Summary {
    pub fn from_samples(samples: &[Duration], errors: usize) -> Self {
        let mut us: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1e6).collect();
        us.sort_by(f64::total_cmp);
        let n = us.len();
        let total: f64 = us.iter().sum();
        let mean = if n == 0 { 0.0 } else { total / n as f64 };
        let var = if n < 2 {
            0.0
        } else {
            us.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1) as f64
        };
        Self {
            samples: n,
            errors,
            min_us: us.first().copied().unwrap_or(0.0),
            mean_us: mean,
            stdev_us: var.sqrt(),
            p50_us: percentile(&us, 50.0),
            p95_us: percentile(&us, 95.0),
            p99_us: percentile(&us, 99.0),
            max_us: us.last().copied().unwrap_or(0.0),
            ops_per_sec: if total > 0.0 {
                n as f64 / (total / 1e6)
            } else {
                0.0
            },
            p95_reliable: n >= MIN_SAMPLES_FOR_P95,
            p99_reliable: n >= MIN_SAMPLES_FOR_P99,
        }
    }
}

/// Nearest-rank percentile of an ascending slice (0.0 when empty).
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Median with interpolation for even sample counts.
pub(crate) fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    Some((sorted[(sorted.len() - 1) / 2] + sorted[sorted.len() / 2]) / 2.0)
}

/// Seeded Fisher–Yates shuffle using SplitMix64 for a stable random sequence.
pub(crate) fn shuffle<T>(values: &mut [T], seed: u64) {
    let mut state = seed;
    for i in (1..values.len()).rev() {
        values.swap(i, (split_mix_64(&mut state) % (i as u64 + 1)) as usize);
    }
}

/// The next number of the SplitMix64 sequence that starts at `state`.
pub(crate) fn split_mix_64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e3779b97f4a7c15);
    let mut mixed = *state;
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d049bb133111eb);
    mixed ^ (mixed >> 31)
}

/// Geometric mean of paired ratios, with a 95% interval.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct RatioInterval {
    pub(crate) mean: f64,
    pub(crate) low: f64,
    pub(crate) high: f64,
}

/// Uses a t interval on the logarithms. `None` with fewer than two ratios, or
/// if any ratio is not positive and finite.
pub(crate) fn geometric_mean_interval(ratios: &[f64]) -> Option<RatioInterval> {
    if ratios.len() < 2 || ratios.iter().any(|r| !r.is_finite() || *r <= 0.0) {
        return None;
    }
    let count = ratios.len() as f64;
    let logs: Vec<f64> = ratios.iter().map(|ratio| ratio.ln()).collect();
    let mean = logs.iter().sum::<f64>() / count;
    let variance = logs.iter().map(|log| (log - mean).powi(2)).sum::<f64>() / (count - 1.0);
    let margin = t_critical_95(ratios.len() - 1) * (variance / count).sqrt();
    Some(RatioInterval {
        mean: mean.exp(),
        low: (mean - margin).exp(),
        high: (mean + margin).exp(),
    })
}

/// The smallest ratio above 1.0 whose 95% interval excludes 1.0 in about four of
/// five runs, if the logarithms of the paired ratios have this deviation.
/// `None` with fewer than two pairs.
pub(crate) fn detectable_ratio(log_deviation: f64, pairs: usize) -> Option<f64> {
    /// 80% quantile of the standard normal distribution.
    const POWER_80: f64 = 0.841_621;

    if pairs < 2 {
        return None;
    }
    let error = log_deviation / (pairs as f64).sqrt();
    Some(((t_critical_95(pairs - 1) + POWER_80) * error).exp())
}

/// Two-sided 95% critical value of Student's t distribution. Integrates the
/// density with Simpson's rule and bisects.
fn t_critical_95(degrees: usize) -> f64 {
    use std::f64::consts::PI;

    const STEPS: usize = 2_000;
    let freedom = degrees as f64;
    // Gamma((n + 1) / 2) / Gamma(n / 2), from its value at n = 1 or n = 2.
    let first = if degrees % 2 == 1 { 1 } else { 2 };
    let mut gamma_ratio = if first == 1 {
        1.0 / PI.sqrt()
    } else {
        PI.sqrt() / 2.0
    };
    for n in (first..degrees).step_by(2) {
        gamma_ratio *= (n + 1) as f64 / n as f64;
    }
    let scale = gamma_ratio / (freedom * PI).sqrt();
    let density = |t: f64| scale * (1.0 + t * t / freedom).powf(-(freedom + 1.0) / 2.0);
    let central = |limit: f64| {
        let step = limit / STEPS as f64;
        let mut sum = density(0.0) + density(limit);
        for i in 1..STEPS {
            sum += density(i as f64 * step) * if i % 2 == 1 { 4.0 } else { 2.0 };
        }
        2.0 * sum * step / 3.0
    };
    // One degree of freedom has the largest value, 12.7.
    let (mut low, mut high) = (0.0, 13.0);
    for _ in 0..50 {
        let middle = (low + high) / 2.0;
        if central(middle) < 0.95 {
            low = middle;
        } else {
            high = middle;
        }
    }
    (low + high) / 2.0
}

fn ln_choose(n: u64, k: u64) -> f64 {
    (1..=k)
        .map(|i| ((n - k + i) as f64).ln() - (i as f64).ln())
        .sum()
}

/// Two-sided Fisher exact test of the table `[[a, b], [c, d]]`: the probability
/// of all tables that are at most as likely as this one.
pub(crate) fn fisher_exact(a: u64, b: u64, c: u64, d: u64) -> f64 {
    // Equally likely tables can differ by rounding.
    const TOLERANCE: f64 = 1.0 + 1e-7;
    let (row, column, total) = (a + b, a + c, a + b + c + d);
    let probability = |x: u64| {
        (ln_choose(row, x) + ln_choose(total - row, column - x) - ln_choose(total, column)).exp()
    };
    let observed = probability(a);
    let lowest = column.saturating_sub(total - row);
    (lowest..=row.min(column))
        .map(probability)
        .filter(|p| *p <= observed * TOLERANCE)
        .sum::<f64>()
        .min(1.0)
}

/// Two-sided exact McNemar test on the pairs that differ in each direction.
pub(crate) fn mcnemar_exact(first_only: u64, second_only: u64) -> f64 {
    // Adds the terms C(total, k) / 2^total from the smallest. Without logarithms,
    // small tables have exact results.
    let total = first_only + second_only;
    let mut term = (0..total).fold(1.0, |term, _| term / 2.0);
    let mut tail = 0.0;
    for k in 0..=first_only.min(second_only) {
        tail += term;
        term = term * (total - k) as f64 / (k + 1) as f64;
    }
    (2.0_f64 * tail).min(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_critical_values_match_the_tables() {
        for (degrees, expected) in [
            (1, 12.706),
            (2, 4.303),
            (4, 2.776),
            (15, 2.131),
            (19, 2.093),
            (30, 2.042),
        ] {
            let actual = t_critical_95(degrees);
            assert!((actual - expected).abs() < 0.001, "{degrees}: {actual}");
        }
    }

    #[test]
    fn exact_tests_match_known_values() {
        // Fisher's tea tasting: 34 / 70.
        assert!((fisher_exact(3, 1, 1, 3) - 34.0 / 70.0).abs() < 1e-9);
        assert!((fisher_exact(5, 0, 0, 5) - 2.0 / 252.0).abs() < 1e-9);
        assert_eq!(fisher_exact(20, 0, 20, 0), 1.0);
        assert_eq!(mcnemar_exact(1, 6), 0.125);
        assert_eq!(mcnemar_exact(0, 0), 1.0);
        assert_eq!(mcnemar_exact(3, 3), 1.0);
    }

    #[test]
    fn detectable_ratio_matches_a_hand_calculation() {
        assert_eq!(detectable_ratio(0.4, 1), None);
        // (2.093 + 0.842) * 0.4 / sqrt(20) = 0.2625
        let ratio = detectable_ratio(0.4, 20).unwrap();
        assert!((ratio - 1.300).abs() < 0.001, "{ratio}");
        assert_eq!(detectable_ratio(0.0, 20), Some(1.0));
    }

    #[test]
    fn ratio_intervals_need_two_positive_ratios() {
        assert_eq!(geometric_mean_interval(&[0.5]), None);
        assert_eq!(geometric_mean_interval(&[0.5, 0.0]), None);
        let interval = geometric_mean_interval(&[0.5, 2.0]).unwrap();
        assert!((interval.mean - 1.0).abs() < 1e-12);
        assert!((interval.low * interval.high - 1.0).abs() < 1e-9);
    }
}
