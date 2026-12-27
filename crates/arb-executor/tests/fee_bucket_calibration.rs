//! Calibration & comparison harness for landing fee-bucket strategies.
//!
//! IMPORTANT: Uses a **deterministic synthetic calibration simulation** anchored
//! to the observed Jito tip-floor percentiles (`p50 = 1,000`, `p75 = 1,444`,
//! `ema = 1,632`, `p95 = 141,736` lamports). This does NOT claim real mainnet
//! landing improvement; it objectively compares bucket resolution, sparsity,
//! prediction error (Brier/MAE), calibration error (ECE), and hot-path speed
//! across Fixed, Adaptive, Logarithmic, and Hybrid schemes in pure integer math.

use arb_executor::landing::{BucketScheme, LandingTracker, FEE_BUCKET_LAMPORTS, PROBABILITY_SCALE};
use std::time::Instant;

/// Deterministic SplitMix64 PRNG for reproducible calibration runs.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_range(&mut self, upper_excl: u64) -> u64 {
        if upper_excl <= 1 {
            return 0;
        }
        self.next_u64() % upper_excl
    }
}

/// True synthetic landing probability (in `0..=10_000` bps) anchored to the
/// observed Jito tip-floor regime: steep transition between `p50=1,000` and
/// `p75=1,444`, moderate gains up to `10,000`, flattening around `p95=141,736`.
/// Pure integer piecewise-linear curve (no floats).
fn synthetic_true_prob_bps(fee_lamports: u64) -> u64 {
    const KNOTS: [(u64, u64); 10] = [
        (0, 200),         // 2%
        (999, 1_500),     // 15% below p50
        (1_000, 3_000),   // 30% at p50
        (1_444, 6_500),   // 65% at p75
        (1_632, 7_400),   // 74% at EMA
        (2_481, 8_400),   // 84% at anti-spam PF + p75
        (5_000, 9_000),   // 90%
        (10_000, 9_300),  // 93%
        (141_736, 9_800), // 98% at p95
        (1_000_000, 9_950),
    ];
    if fee_lamports <= KNOTS[0].0 {
        return KNOTS[0].1;
    }
    for pair in KNOTS.windows(2) {
        let (x0, y0) = pair[0];
        let (x1, y1) = pair[1];
        if fee_lamports <= x1 {
            let span = x1 - x0;
            if span == 0 {
                return y1;
            }
            let num = u128::from(y1 - y0) * u128::from(fee_lamports - x0);
            return y0 + u64::try_from(num / u128::from(span)).unwrap_or(0);
        }
    }
    9_950
}

/// Sample a bid distribution reflecting real searcher clustering:
/// heavy mass near p50/p75/EMA/anti-spam+p75, moderate mid-range, sparse p95 spikes.
fn sample_bid(rng: &mut SplitMix64) -> u64 {
    let bucket = rng.next_range(100);
    if bucket < 20 {
        // Below p50: 500..999
        500 + rng.next_range(500)
    } else if bucket < 45 {
        // Tight around p50..p75: 1,000..1,499
        1_000 + rng.next_range(500)
    } else if bucket < 65 {
        // EMA & above-p75 competitive band: 1,500..2,999
        1_500 + rng.next_range(1_500)
    } else if bucket < 80 {
        // Higher low-fee bids still inside legacy bucket 0: 3,000..9,999
        3_000 + rng.next_range(7_000)
    } else if bucket < 92 {
        // Mid regime: 10,000..49,999
        10_000 + rng.next_range(40_000)
    } else if bucket < 98 {
        // Congestion / p95 spike: 100,000..200,000
        100_000 + rng.next_range(100_001)
    } else {
        // Extreme outliers: 250,000..2,000,000
        250_000 + rng.next_range(1_750_001)
    }
}

struct EvalMetrics {
    name: &'static str,
    active_buckets: usize,
    warm_buckets: usize,
    cold_buckets: usize,
    min_samples: u64,
    median_samples: u64,
    max_samples: u64,
    bucket_hit_rate_bps: u64,
    brier_x1e6: u128,
    mae_bps: u128,
    ece_bps: u128,
    record_ns_per_op: u128,
    query_ns_per_op: u128,
    regime_stats: Vec<(&'static str, u64, u64, u64, u64)>, // (label, n, actual_bps, pred_bps, mae_bps)
}

fn regime_index(fee: u64) -> usize {
    if fee < 1_000 {
        0
    } else if fee < 1_500 {
        1
    } else if fee < 2_500 {
        2
    } else if fee < 10_000 {
        3
    } else if fee < 100_000 {
        4
    } else {
        5
    }
}

const REGIME_LABELS: [&str; 6] = [
    "<1,000 (<p50)",
    "1,000..1,499 (p50..p75)",
    "1,500..2,499 (EMA..bundle)",
    "2,500..9,999 (legacy bkt0)",
    "10,000..99,999 (mid)",
    ">=100,000 (p95+ tail)",
];

fn evaluate_scheme(
    name: &'static str,
    scheme: BucketScheme,
    train: &[(u64, bool)],
    test: &[(u64, bool, u64)], // (fee, landed, true_prob_bps)
    alpha_bps: u16,
    min_samples: u32,
) -> EvalMetrics {
    let tracker = LandingTracker::with_scheme(alpha_bps, min_samples, scheme);

    let t_rec = Instant::now();
    for &(fee, landed) in train {
        tracker.record(fee, landed);
    }
    let record_ns_per_op = t_rec.elapsed().as_nanos() / u128::try_from(train.len()).unwrap_or(1);

    let diags = tracker.bucket_diagnostics();
    let active_buckets = diags.len();
    let warm_buckets = diags.iter().filter(|d| d.warm).count();
    let cold_buckets = active_buckets - warm_buckets;
    let mut counts: Vec<u64> = diags.iter().map(|d| d.samples).collect();
    counts.sort_unstable();
    let min_s = counts.first().copied().unwrap_or(0);
    let max_s = counts.last().copied().unwrap_or(0);
    let median_s = if counts.is_empty() {
        0
    } else {
        counts[counts.len() / 2]
    };

    let mut brier_sum: u128 = 0;
    let mut mae_sum_bps: u128 = 0;
    let mut bucket_hits: u64 = 0;
    // 10-bin calibration diagram (0..10%, 10..20%, ..., 90..100%).
    let mut cal_n = [0u128; 10];
    let mut cal_pred_sum = [0u128; 10];
    let mut cal_true_sum = [0u128; 10];

    let mut r_n = [0u64; 6];
    let mut r_landed = [0u64; 6];
    let mut r_pred_sum = [0u128; 6];
    let mut r_mae_sum = [0u128; 6];

    let t_qry = Instant::now();
    for &(fee, landed, true_bps) in test {
        let est = tracker.probability_with_source(fee);
        let pred_bps = match est {
            Some(e) => {
                if e.from_fee_bucket {
                    bucket_hits += 1;
                }
                (e.numerator * 10_000) / e.denominator
            }
            None => 5_000,
        };
        let pred_1e6 = (pred_bps * PROBABILITY_SCALE) / 10_000;
        let obs_1e6 = if landed { PROBABILITY_SCALE } else { 0 };
        let diff_1e6 = pred_1e6.abs_diff(obs_1e6);
        brier_sum += (diff_1e6 * diff_1e6) / PROBABILITY_SCALE;
        let err_vs_true = pred_bps.abs_diff(u128::from(true_bps));
        mae_sum_bps += err_vs_true;

        let cal_bin = usize::try_from((pred_bps / 1_000).min(9)).unwrap_or(9);
        cal_n[cal_bin] += 1;
        cal_pred_sum[cal_bin] += pred_bps;
        cal_true_sum[cal_bin] += if landed { 10_000 } else { 0 };

        let r = regime_index(fee);
        r_n[r] += 1;
        if landed {
            r_landed[r] += 1;
        }
        r_pred_sum[r] += pred_bps;
        r_mae_sum[r] += err_vs_true;
    }
    let query_ns_per_op = t_qry.elapsed().as_nanos() / u128::try_from(test.len()).unwrap_or(1);

    let test_len = u128::try_from(test.len()).unwrap_or(1);
    let mut ece_num: u128 = 0;
    for i in 0..10 {
        if let (Some(avg_pred), Some(avg_obs)) = (
            cal_pred_sum[i].checked_div(cal_n[i]),
            cal_true_sum[i].checked_div(cal_n[i]),
        ) {
            ece_num += cal_n[i] * avg_pred.abs_diff(avg_obs);
        }
    }

    let regime_stats = (0..6)
        .map(|i| {
            let n = r_n[i].max(1);
            (
                REGIME_LABELS[i],
                r_n[i],
                (r_landed[i] * 10_000) / n,
                u64::try_from(r_pred_sum[i] / u128::from(n)).unwrap_or(0),
                u64::try_from(r_mae_sum[i] / u128::from(n)).unwrap_or(0),
            )
        })
        .collect();

    EvalMetrics {
        name,
        active_buckets,
        warm_buckets,
        cold_buckets,
        min_samples: min_s,
        median_samples: median_s,
        max_samples: max_s,
        bucket_hit_rate_bps: (bucket_hits * 10_000) / u64::try_from(test.len()).unwrap_or(1),
        brier_x1e6: brier_sum / test_len,
        mae_bps: mae_sum_bps / test_len,
        ece_bps: ece_num / test_len,
        record_ns_per_op,
        query_ns_per_op,
        regime_stats,
    }
}

#[test]
fn compare_fixed_adaptive_logarithmic_and_hybrid_bucket_schemes() {
    let mut rng = SplitMix64(0x501A_4A48_4654_2026);
    let mut train = Vec::with_capacity(4_000);
    let mut train_fees = Vec::with_capacity(4_000);
    for _ in 0..4_000 {
        let fee = sample_bid(&mut rng);
        let p = synthetic_true_prob_bps(fee);
        let landed = rng.next_range(10_000) < p;
        train.push((fee, landed));
        train_fees.push(fee);
    }
    let mut test = Vec::with_capacity(2_000);
    for _ in 0..2_000 {
        let fee = sample_bid(&mut rng);
        let p = synthetic_true_prob_bps(fee);
        let landed = rng.next_range(10_000) < p;
        test.push((fee, landed, p));
    }

    let alpha_bps = 1_000; // 10% EWMA for responsive yet low-variance tracking
    let min_samples = 8;

    let schemes = [
        (
            "fixed_10000 (legacy v1)",
            BucketScheme::fixed(FEE_BUCKET_LAMPORTS),
        ),
        ("fixed_500", BucketScheme::fixed(500)),
        (
            "logarithmic (500, sub=4)",
            BucketScheme::default_logarithmic(),
        ),
        (
            "hybrid_500 (0..5k@500, 5k..25k@2.5k, log4)",
            BucketScheme::Hybrid {
                fine_max_lamports: 5_000,
                fine_width_lamports: 500,
                mid_max_lamports: 25_000,
                mid_width_lamports: 2_500,
                log_sub_buckets_per_doubling: 4,
            },
        ),
        ("hybrid_250 (default v2)", BucketScheme::default_hybrid()),
        (
            "adaptive_32 (quantile)",
            BucketScheme::adaptive_from_samples(&train_fees, 32),
        ),
    ];

    let mut results = Vec::new();
    for (name, scheme) in schemes {
        results.push(evaluate_scheme(
            name,
            scheme,
            &train,
            &test,
            alpha_bps,
            min_samples,
        ));
    }

    println!("=== FEE BUCKET CALIBRATION (SYNTHETIC SIMULATION, NOT MAINNET LANDING DATA) ===");
    println!(
        "{:<42} | {:>4} | {:>4}/{:<4} | {:>5}/{:>5}/{:<5} | {:>6} | {:>8} | {:>6} | {:>6} | {:>7}/{:<7}",
        "scheme", "bkts", "warm", "cold", "min", "med", "max", "hit%", "brier*1e6", "mae", "ece", "rec_ns", "qry_ns"
    );
    for m in &results {
        println!(
            "{:<42} | {:>4} | {:>4}/{:<4} | {:>5}/{:>5}/{:<5} | {:>5}.{} | {:>9} | {:>4}bp | {:>4}bp | {:>7}/{:<7}",
            m.name,
            m.active_buckets,
            m.warm_buckets,
            m.cold_buckets,
            m.min_samples,
            m.median_samples,
            m.max_samples,
            m.bucket_hit_rate_bps / 100,
            (m.bucket_hit_rate_bps % 100) / 10,
            m.brier_x1e6,
            m.mae_bps,
            m.ece_bps,
            m.record_ns_per_op,
            m.query_ns_per_op
        );
    }

    println!("\n=== PER-REGIME BREAKDOWN (legacy fixed_10000 vs hybrid_250 vs adaptive_32) ===");
    for m in [&results[0], &results[4], &results[5]] {
        println!("-- {} --", m.name);
        for (label, n, actual, pred, mae) in &m.regime_stats {
            println!(
                "  {:<28} n={:>4} actual={:>4}bp pred={:>4}bp mae={:>4}bp",
                label, n, actual, pred, mae
            );
        }
    }

    let legacy = &results[0];
    let hybrid_250 = &results[4];
    let log_s = &results[2];
    let adaptive = &results[5];

    // Core proof: legacy 10,000-lamport bucket MUST have materially worse MAE
    // and ECE in the low-fee regime than fine-grained Hybrid, Logarithmic, and Adaptive.
    assert!(
        hybrid_250.mae_bps < legacy.mae_bps,
        "hybrid_250 MAE ({}) should beat legacy_10000 MAE ({})",
        hybrid_250.mae_bps,
        legacy.mae_bps
    );
    assert!(
        hybrid_250.ece_bps < legacy.ece_bps,
        "hybrid_250 ECE ({}) should beat legacy_10000 ECE ({})",
        hybrid_250.ece_bps,
        legacy.ece_bps
    );
    assert!(
        log_s.mae_bps < legacy.mae_bps,
        "logarithmic MAE ({}) should beat legacy_10000 MAE ({})",
        log_s.mae_bps,
        legacy.mae_bps
    );
    assert!(
        adaptive.mae_bps < legacy.mae_bps,
        "adaptive MAE ({}) should beat legacy_10000 MAE ({})",
        adaptive.mae_bps,
        legacy.mae_bps
    );
    // Low-fee regime (< p50) must improve drastically compared to legacy bucket 0.
    assert!(
        hybrid_250.regime_stats[0].4 < legacy.regime_stats[0].4,
        "hybrid_250 <p50 MAE ({}) must beat legacy ({})",
        hybrid_250.regime_stats[0].4,
        legacy.regime_stats[0].4
    );
    assert!(
        hybrid_250.regime_stats[1].4 < legacy.regime_stats[1].4,
        "hybrid_250 p50..p75 MAE ({}) must beat legacy ({})",
        hybrid_250.regime_stats[1].4,
        legacy.regime_stats[1].4
    );
    // `fixed_500` fragments tail spikes into huge numbers of sparse/cold buckets.
    let fixed_500 = &results[1];
    assert!(
        fixed_500.active_buckets > hybrid_250.active_buckets * 3,
        "fixed_500 ({}) should waste far more buckets than hybrid_250 ({})",
        fixed_500.active_buckets,
        hybrid_250.active_buckets
    );
}
