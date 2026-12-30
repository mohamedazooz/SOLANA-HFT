//! Integration tests verifying Pricing, Jito Tip, Priority Fee, and Landing
//! probability invariants across `arb-strategy` and `arb-executor`.

use arb_executor::landing::{BucketScheme, LandingTracker, PROBABILITY_SCALE};
use arb_executor::tip_floor::{
    clamp_tip_to_floor, select_jito_tip, JitoTipDecision, JitoTipRejection, JitoTipStrategy,
    TipFloorSnapshot,
};
use arb_strategy::costs::WSOL_MINT;
use arb_strategy::evaluation::expected_value;
use arb_strategy::ExternalCosts;

fn fresh_snapshot(now_ms: u64) -> TipFloorSnapshot {
    TipFloorSnapshot {
        p50_lamports: 1_000,
        p75_lamports: 1_444,
        p90_lamports: 0,
        p95_lamports: 141_736,
        ema_p50_lamports: 1_632,
        fetched_at_ms: now_ms.saturating_sub(500),
        ttl_ms: 10_000,
        leader_available: Some(true),
    }
}

#[test]
fn stale_and_missing_tip_floor_are_never_treated_as_competitive() {
    let now_ms = 50_000;
    let mut stale = fresh_snapshot(now_ms);
    stale.fetched_at_ms = 1_000; // age 49s > 10s ttl
    assert!(stale.is_stale(now_ms));

    let strategy = JitoTipStrategy::default();
    let JitoTipDecision::Tip(q_stale) =
        select_jito_tip(Some(&stale), &strategy, 100_000, 200_000, now_ms)
    else {
        panic!("stale snapshot should fall back conservatively, not panic");
    };
    assert!(q_stale.data_stale);
    assert!(!q_stale.competitive);
    assert_eq!(q_stale.market_floor_lamports, 0);

    let JitoTipDecision::Tip(q_none) = select_jito_tip(None, &strategy, 100_000, 200_000, now_ms)
    else {
        panic!("missing snapshot should report stale");
    };
    assert!(q_none.data_stale);
    assert!(!q_none.competitive);
}

#[test]
fn tip_or_priority_fee_increase_reduces_net_profit_and_rejects_unprofitable() {
    let gross_profit_raw: i128 = 5_000; // 5,000 lamports gross in WSOL
    let base_fee = 5_000u64;
    let priority_fee = 1_000u64;
    let tip_low = 1_000u64;
    let tip_high = 141_736u64;

    let cost_low = ExternalCosts {
        network_fee_lamports: base_fee,
        priority_fee_lamports: priority_fee,
        tip_lamports: tip_low,
        raw_per_lamport: Some((1, 1)),
    };
    let net_low = gross_profit_raw
        - i128::try_from(
            arb_strategy::convert_costs_conservative(
                cost_low.total_lamports().unwrap(),
                &WSOL_MINT,
                cost_low.raw_per_lamport,
            )
            .unwrap(),
        )
        .unwrap();
    assert!(net_low < 0, "total external cost 7,000 exceeds gross 5,000");

    // Verify p95 floor rejects when budget cannot cover it.
    let snap = fresh_snapshot(10_000);
    let aggr = JitoTipStrategy {
        target_percentile_bps: 9_500,
        max_profit_share_bps: 3_000,
        ..JitoTipStrategy::default()
    };
    assert_eq!(
        select_jito_tip(Some(&snap), &aggr, 100_000, 200_000, 10_000),
        JitoTipDecision::Rejected(JitoTipRejection::BudgetBelowMarketFloor {
            budget: 30_000,
            required: 141_736
        })
    );

    // Clamp must never exceed profit share or max cap.
    assert_eq!(clamp_tip_to_floor(2_000, Some(tip_high), 50_000), 2_000);
    assert_eq!(clamp_tip_to_floor(200_000, Some(tip_high), 50_000), 50_000);
}

#[test]
fn landing_ev_tracks_actual_bid_change_under_hybrid_v2_buckets() {
    let tracker = LandingTracker::with_scheme(10_000, 1, BucketScheme::default_hybrid());
    // Below p50 (bid = 900) lands 10%; at p75 + anti-spam PF (bid = 2,481) lands 90%.
    tracker.record(900, false);
    tracker.record(2_481, true);

    let p_low = tracker.probability(900).unwrap();
    let p_high = tracker.probability(2_481).unwrap();
    assert_eq!(p_low, (0, PROBABILITY_SCALE));
    assert_eq!(p_high, (PROBABILITY_SCALE, PROBABILITY_SCALE));

    let ev_low = expected_value(10_000, p_low).unwrap();
    let ev_high = expected_value(8_419, p_high).unwrap(); // paid +1,581 extra tip/fee
    assert!(ev_high > ev_low);

    // Under legacy 10,000-lamport buckets both bids would collide in bucket 0!
    let legacy = LandingTracker::with_fee_bucket_lamports(10_000, 1, 10_000);
    legacy.record(900, false);
    legacy.record(2_481, true);
    assert_eq!(legacy.probability(900), legacy.probability(2_481));
}
