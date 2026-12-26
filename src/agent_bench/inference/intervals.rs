//! Finite-sample intervals for independent pairs. No simulation or fitted variance.

use serde::Serialize;

#[derive(Debug, Serialize)]
pub(super) struct Interval {
    pub low: f64,
    pub high: f64,
}

/// Binomial probabilities normalized from their mode, so even 1,000 pairs
/// with a small probability need no factorials or tiny initial probability.
fn binomial(n: usize, p: f64) -> Vec<f64> {
    let mode = (((n + 1) as f64 * p) as usize).min(n);
    let mut mass = vec![0.0; n + 1];
    mass[mode] = 1.0;
    for k in (1..=mode).rev() {
        mass[k - 1] = mass[k] * k as f64 * (1.0 - p) / ((n - k + 1) as f64 * p);
    }
    for k in mode..n {
        mass[k + 1] = mass[k] * (n - k) as f64 * p / ((k + 1) as f64 * (1.0 - p));
    }
    let total: f64 = mass.iter().sum();
    for probability in &mut mass {
        *probability /= total;
    }
    mass
}

/// One-sided Clopper-Pearson lower limit, by inversion of the upper tail.
fn lower(k: usize, n: usize, tail: f64) -> f64 {
    if k == 0 {
        return 0.0;
    }
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..55 {
        let mid = (lo + hi) / 2.0;
        if binomial(n, mid)[k..].iter().sum::<f64>() < tail {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Each discordance count is marginally binomial over *all* pairs. Split
/// alpha over both counts and both tails, then subtract opposing limits.
/// The union bound needs no independence between gains and losses.
pub(super) fn correctness(gains: usize, losses: usize, n: usize, alpha: f64) -> Interval {
    let tail = alpha / 4.0;
    let bound = |a, b| lower(a, n, tail) + lower(n - b, n, tail) - 1.0;
    Interval {
        low: bound(gains, losses),
        high: -bound(losses, gains),
    }
}

/// Smallest number of ratios strictly beyond a margin required to put
/// the whole two-sided median interval beyond it. n + 1 means impossible.
fn critical(n: usize, alpha: f64) -> usize {
    let mut tail = 0.0;
    for (k, mass) in binomial(n, 0.5).iter().enumerate().rev() {
        tail += mass;
        if tail > alpha / 2.0 {
            return k + 1;
        }
    }
    n + 1
}

pub(super) fn median(sorted: &[f64], alpha: f64) -> Option<Interval> {
    let n = sorted.len();
    let k = critical(n, alpha);
    (k <= n).then(|| Interval {
        low: sorted[n - k],
        high: sorted[k - 1],
    })
}

/// Design scenario, independent of observed outcomes. With no gains, NI
/// is equivalent to an upper confidence limit on losses below the margin.
/// Invert at that margin directly instead of calculating n + 1 intervals.
#[derive(Debug, Serialize)]
pub(super) struct Power {
    cost: f64,
    non_inferiority: f64,
    pub joint: f64,
}

pub(super) fn power(n: usize, alpha: f64) -> Power {
    let k = critical(n, alpha);
    let cost: f64 = binomial(n, super::CHEAPER_PROBABILITY)[k..].iter().sum();
    let mut tail = 0.0;
    let mut non_inferiority = 0.0;
    let losses = binomial(n, super::LOSS_PROBABILITY);
    for (count, probability) in binomial(n, super::PASS_MARGIN).into_iter().enumerate() {
        tail += probability;
        if tail >= alpha / 4.0 {
            break;
        }
        non_inferiority += losses[count];
    }
    Power {
        cost,
        non_inferiority,
        joint: cost * non_inferiority,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_discordance_does_not_prove_equivalence() {
        let ci = correctness(0, 0, 20, 0.025);
        let width = 1.0 - (0.025_f64 / 4.0).powf(1.0 / 20.0);
        assert!((ci.low + width).abs() < 1e-12 && (ci.high - width).abs() < 1e-12);
        assert!(ci.low < -0.05);
        let all_gain = correctness(20, 0, 20, 0.025);
        assert!((all_gain.low - (1.0 - 2.0 * width)).abs() < 1e-12);
        assert_eq!(all_gain.high, 1.0);
        assert_eq!(correctness(0, 20, 20, 0.025).high, -all_gain.low);
    }

    #[test]
    fn discrete_sign_test_and_adjustment() {
        // P(X >= 9) = 11/1024, P(X >= 8) = 56/1024 under the null.
        assert_eq!(critical(10, 0.025), 9);
        assert_eq!(critical(10, 0.0125), 10);
        assert!(median(&[0.8; 6], 0.025).is_none());
        let ci = median(&[0.8, 0.8, 0.8, 0.8, 0.8, 0.8, 0.8, 0.8, 0.9, 0.9], 0.025)
            .expect("ten pairs support a finite interval");
        assert_eq!(ci.high, 0.9);
    }

    #[test]
    fn power_matches_binomial_thresholds() {
        let small = power(10, 0.025);
        assert!((small.cost - (0.8_f64.powi(10) + 10.0 * 0.8_f64.powi(9) * 0.2)).abs() < 1e-12);
        assert_eq!(small.joint, 0.0);
        // 0.95^98 > .00625 > 0.95^99. At 99 pairs only zero losses qualify.
        assert_eq!(power(98, 0.025).non_inferiority, 0.0);
        assert!((power(99, 0.025).non_inferiority - 0.99_f64.powi(99)).abs() < 1e-12);
        assert_eq!(power(99, 0.0125).joint, 0.0);
        assert!(power(1000, 0.025).joint > 0.99);
    }
}
