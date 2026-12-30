//! Curated target-market inventory mode (F-03).
//!
//! Explicit, opt-in (`SCAN_CURATED_MARKETS=1`) per-market funnel over the
//! eight tasked markets. Mint addresses come from the verified
//! `arb-pool-filter::majors` catalog (live-verified 2026-12-29 via
//! on-chain MPL metadata — see `crates/arb-pool-filter/src/majors.rs`);
//! nothing is invented here. A market is never reported "covered" merely
//! because a pool exists: every market ends in an explicit funnel state
//! with a typed reason, and silent disappearance between stages is
//! impossible by construction (the classifier is total over its inputs).

use arb_pool_filter::majors;
use serde_json::Value;
use solana_pubkey::Pubkey;
use std::collections::HashSet;

use super::{Candidate, Pool};

/// One curated market: label plus its two verified mints (order-free).
#[derive(Debug, Clone, Copy)]
pub(super) struct CuratedMarket {
    pub(super) label: &'static str,
    pub(super) mint_a: Pubkey,
    pub(super) mint_b: Pubkey,
}

/// The eight tasked target markets. `SOL` is the wrapped-SOL mint used by
/// every pool/route in this scanner. Note `JUP` here is the Jupiter token
/// (`JUPyiwrY…` in the majors catalog); `J1toso1u…` is JitoSOL, a
/// different mint that the earlier readiness report conflated with JUP.
pub(super) const CURATED_MARKETS: &[CuratedMarket] = &[
    CuratedMarket {
        label: "SOL/USDC",
        mint_a: majors::WSOL.mint,
        mint_b: majors::USDC.mint,
    },
    CuratedMarket {
        label: "SOL/USDT",
        mint_a: majors::WSOL.mint,
        mint_b: majors::USDT.mint,
    },
    CuratedMarket {
        label: "JUP/SOL",
        mint_a: majors::JUP.mint,
        mint_b: majors::WSOL.mint,
    },
    CuratedMarket {
        label: "WBTC/SOL",
        mint_a: majors::WBTC.mint,
        mint_b: majors::WSOL.mint,
    },
    CuratedMarket {
        label: "ZEC/SOL",
        mint_a: majors::ZEC.mint,
        mint_b: majors::WSOL.mint,
    },
    CuratedMarket {
        label: "ANT/USDC",
        mint_a: majors::ANT.mint,
        mint_b: majors::USDC.mint,
    },
    CuratedMarket {
        label: "NVDAx/SOL",
        mint_a: majors::NVDAX.mint,
        mint_b: majors::WSOL.mint,
    },
    CuratedMarket {
        label: "WSOL/PUMP",
        mint_a: majors::WSOL.mint,
        mint_b: majors::PUMP.mint,
    },
];

pub(super) fn curated_markets_enabled() -> bool {
    std::env::var("SCAN_CURATED_MARKETS").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

fn pair_matches(market: &CuratedMarket, mint_x: Pubkey, mint_y: Pubkey) -> bool {
    (mint_x == market.mint_a && mint_y == market.mint_b)
        || (mint_x == market.mint_b && mint_y == market.mint_a)
}

/// Labels of markets that were left merely scheduled by the Phase-2
/// curated run and therefore receive dispatch priority in Phase 3.
pub(super) const PRIORITY_MARKET_LABELS: &[&str] = &["JUP/SOL", "WBTC/SOL", "ZEC/SOL", "WSOL/PUMP"];

/// Pool keys belonging to priority markets (bounded fairness: their
/// routes are admitted at WS-triggered tier instead of first-quote tier,
/// so they cannot starve behind the full 141-route universe; scheduler
/// aging still applies on top).
pub(super) fn priority_market_pool_keys(pools: &[Pool]) -> HashSet<Pubkey> {
    let priority_markets: Vec<&CuratedMarket> = CURATED_MARKETS
        .iter()
        .filter(|market| PRIORITY_MARKET_LABELS.contains(&market.label))
        .collect();
    pools
        .iter()
        .filter(|pool| {
            priority_markets
                .iter()
                .any(|market| pair_matches(market, pool.mint_x, pool.mint_y))
        })
        .map(|pool| pool.key)
        .collect()
}

/// Pools restricted to the curated pairs (explicit inventory mode).
/// Order and duplicates are preserved from the input inventory.
pub(super) fn curated_pair_pools(pools: &[Pool]) -> Vec<Pool> {
    pools
        .iter()
        .filter(|pool| {
            CURATED_MARKETS
                .iter()
                .any(|market| pair_matches(market, pool.mint_x, pool.mint_y))
        })
        .cloned()
        .collect()
}

/// Map a rejection/uncertainty reason to a typed deferred subreason.
/// Prefer the most advanced profitability stage seen across all routes
/// touching a curated market. The classification waterfall is ordered from
/// an independently simulated/provisional positive result down to a gross
/// loss; unknown classes rank last. This makes the market summary independent
/// of candidate iteration order without inventing a numeric PnL comparison.
fn profitability_stage_rank(classification: &str) -> u8 {
    match classification {
        "PROFITABLE_SHADOW" => 0,
        "PROVISIONAL_PROFITABLE" => 1,
        // These two classes are reached only after a positive net result
        // clears the configured minimum; the blocker is verification/funding.
        "OPTIMIZER_UNVERIFIED" => 2,
        "INSUFFICIENT_WALLET_FUNDING" => 3,
        // The remaining profitability classes follow the exact cost waterfall.
        "UNPROFITABLE_AFTER_JITO" => 4,
        "UNPROFITABLE_AFTER_NETWORK_FEES" => 5,
        "UNPROFITABLE_AFTER_FLASH_FEE" => 6,
        "UNPROFITABLE_GROSS" => 7,
        // Non-profit terminal states rank after any measured profitability result.
        "INSUFFICIENT_LIQUIDITY" => 8,
        "INSUFFICIENT_BORROW_LIQUIDITY" => 9,
        "STALE_MARKET_DATA" => 10,
        "EXACT_QUOTE_FAILED" => 11,
        "INVALID_ROUTE" => 12,
        _ => u8::MAX,
    }
}

fn consider_profitability_classification(best: &mut Option<String>, candidate: &str) {
    let should_replace = best
        .as_deref()
        .map(|current| profitability_stage_rank(candidate) < profitability_stage_rank(current))
        .unwrap_or(true);
    if should_replace {
        *best = Some(candidate.to_owned());
    }
}

fn deferred_subreason(reason: &str) -> &'static str {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("uncertain") || lower.contains("recovery is required") {
        "ws_uncertainty_deferred"
    } else if lower.contains("stale") || lower.contains("min_context_slot") {
        "stale_snapshot_deferred"
    } else if lower.contains("cooling down") || lower.contains("cooldown") {
        "provider_cooldown_deferred"
    } else if lower.contains("429") || lower.contains("rate limit") {
        "rate_limited_deferred"
    } else if lower.contains("403") || lower.contains("forbidden") {
        "forbidden_deferred"
    } else if lower.contains("hook")
        || lower.contains("transfer fee")
        || lower.contains("transfer_fee")
    {
        "unsupported_token_extension"
    } else {
        "quote_failure_deferred"
    }
}

/// Build the per-market funnel. Total: every curated market yields exactly
/// one record with an explicit terminal/deferred state and reason.
pub(super) fn build_market_funnels(
    pools: &[Pool],
    candidates: &[Candidate],
    evaluations: &[Value],
    subscribed_keys: &HashSet<Pubkey>,
    observed_keys: &HashSet<Pubkey>,
    ws_confirmed: bool,
) -> Vec<Value> {
    CURATED_MARKETS
        .iter()
        .map(|market| {
            let market_pools: Vec<&Pool> = pools
                .iter()
                .filter(|pool| pair_matches(market, pool.mint_x, pool.mint_y))
                .collect();
            let market_pool_keys: HashSet<Pubkey> =
                market_pools.iter().map(|pool| pool.key).collect();

            // Candidate routes touching any pool of this market.
            let mut market_routes: Vec<usize> = Vec::new();
            for (route_index, candidate) in candidates.iter().enumerate() {
                let touches = market_pool_keys.contains(&candidate.pool_a)
                    || market_pool_keys.contains(&candidate.pool_b)
                    || candidate
                        .route_hops
                        .iter()
                        .any(|hop| market_pool_keys.contains(&hop.pool));
                if touches {
                    market_routes.push(route_index);
                }
            }

            let mut exact_quote_completed = false;
            let mut exact_quote_route_count = 0usize;
            let mut profitability: Option<String> = None;
            let mut profitability_classifications =
                std::collections::BTreeMap::<String, usize>::new();
            let mut marginal_rejected = false;
            let mut deferred_reason: Option<String> = None;
            for &route_index in &market_routes {
                let Some(evaluation) = evaluations.get(route_index) else {
                    continue;
                };
                if evaluation.get("status").and_then(Value::as_str) == Some("awaiting_exact_quote")
                {
                    continue;
                }
                if let Some(classification) = evaluation
                    .get("profitability_classification")
                    .and_then(Value::as_str)
                {
                    exact_quote_completed = true;
                    exact_quote_route_count = exact_quote_route_count.saturating_add(1);
                    let count = profitability_classifications
                        .entry(classification.to_string())
                        .or_default();
                    *count = count.saturating_add(1);
                    consider_profitability_classification(&mut profitability, classification);
                    continue;
                }
                let reason = evaluation
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if reason.contains("marginal") {
                    marginal_rejected = true;
                } else if !reason.is_empty() {
                    // Keep the first typed deferred reason seen for the market.
                    if deferred_reason.is_none() {
                        deferred_reason = Some(reason);
                    }
                }
            }

            let pools_subscribed = market_pool_keys
                .iter()
                .filter(|key| subscribed_keys.contains(*key))
                .count();
            let pools_with_update = market_pool_keys
                .iter()
                .filter(|key| observed_keys.contains(*key))
                .count();

            let (state, reason): (&'static str, String) = if exact_quote_completed {
                match profitability.as_deref() {
                    Some("UNPROFITABLE_GROSS") => ("gross_unprofitable", String::new()),
                    Some("UNPROFITABLE_AFTER_FLASH_FEE")
                    | Some("UNPROFITABLE_AFTER_NETWORK_FEES")
                    | Some("UNPROFITABLE_AFTER_JITO") => {
                        ("net_unprofitable", String::new())
                    }
                    Some("INSUFFICIENT_LIQUIDITY") => {
                        ("insufficient_liquidity", String::new())
                    }
                    Some("STALE_MARKET_DATA") => ("stale_snapshot_deferred", String::new()),
                    Some("EXACT_QUOTE_FAILED") | Some("OPTIMIZER_UNVERIFIED") => {
                        ("quote_failure_deferred", String::new())
                    }
                    Some("PROFITABLE_SHADOW") | Some("PROVISIONAL_PROFITABLE") => (
                        "profitable_requires_simulation_approval",
                        String::new(),
                    ),
                    Some(other) => ("exact_quote_completed", other.to_string()),
                    None => ("exact_quote_completed", String::new()),
                }
            } else if marginal_rejected {
                ("marginal_spread_rejected", String::new())
            } else if let Some(reason) = &deferred_reason {
                (deferred_subreason(reason), reason.clone())
            } else if !market_routes.is_empty() {
                // Route exists but was never evaluated in this window.
                if !ws_confirmed {
                    (
                        "ws_subscription_not_confirmed",
                        "market pools subscribed but shard confirmations incomplete".into(),
                    )
                } else if pools_with_update == 0 {
                    (
                        "awaiting_first_valid_update",
                        "no WS account payload observed for market pools yet".into(),
                    )
                } else {
                    (
                        "scheduled_not_yet_evaluated",
                        "route schedulable but not dispatched within the watch window".into(),
                    )
                }
            } else if !market_pool_keys.is_empty() {
                (
                    "route_graph_disconnected",
                    "market pools discovered and monitored but no candidate route includes them".into(),
                )
            } else {
                (
                    "no_supported_pool_discovered",
                    "no pool for this mint pair in the monitored inventory".into(),
                )
            };

            serde_json::json!({
                "market": market.label,
                "mint_a": market.mint_a.to_string(),
                "mint_b": market.mint_b.to_string(),
                "mint_validation": "verified_majors_catalog_2026-12-29",
                "pools_discovered": market_pools.len(),
                "pools_by_dex": market_pools.iter().fold(serde_json::Map::new(), |mut acc, pool| {
                    let entry = acc.entry(pool.dex.to_string()).or_insert_with(|| serde_json::json!(0));
                    *entry = serde_json::json!(entry.as_u64().unwrap_or(0) + 1);
                    acc
                }),
                "routes_touching_market": market_routes.len(),
                "pools_ws_subscribed": pools_subscribed,
                "pools_with_first_update": pools_with_update,
                "ws_subscriptions_confirmed": ws_confirmed,
                "exact_quote_completed": exact_quote_completed,
                "exact_quote_route_count": exact_quote_route_count,
                "profitability_classification": profitability,
                "profitability_classifications": profitability_classifications,
                "final_state": state,
                "final_reason": reason,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(key: Pubkey, mint_x: Pubkey, mint_y: Pubkey) -> Pool {
        Pool {
            key,
            mint_x,
            mint_y,
            dex: "Meteora-DLMM",
            vault_x: Pubkey::default(),
            vault_y: Pubkey::default(),
            rank: 0,
        }
    }

    #[test]
    fn market_profitability_summary_is_independent_of_route_order() {
        let classifications = [
            "UNPROFITABLE_GROSS",
            "UNPROFITABLE_AFTER_NETWORK_FEES",
            "PROVISIONAL_PROFITABLE",
            "UNPROFITABLE_AFTER_JITO",
        ];
        let mut forward = None;
        for classification in classifications {
            consider_profitability_classification(&mut forward, classification);
        }
        let mut reverse = None;
        for classification in classifications.into_iter().rev() {
            consider_profitability_classification(&mut reverse, classification);
        }
        assert_eq!(forward.as_deref(), Some("PROVISIONAL_PROFITABLE"));
        assert_eq!(forward, reverse);

        let mut positive_but_blocked = None;
        consider_profitability_classification(
            &mut positive_but_blocked,
            "UNPROFITABLE_AFTER_JITO",
        );
        consider_profitability_classification(&mut positive_but_blocked, "OPTIMIZER_UNVERIFIED");
        assert_eq!(
            positive_but_blocked.as_deref(),
            Some("OPTIMIZER_UNVERIFIED")
        );

        consider_profitability_classification(&mut forward, "PROFITABLE_SHADOW");
        assert_eq!(forward.as_deref(), Some("PROFITABLE_SHADOW"));
    }

    #[test]
    fn curated_markets_are_exactly_the_eight_tasked_pairs_with_verified_mints() {
        assert_eq!(CURATED_MARKETS.len(), 8);
        let labels: Vec<&str> = CURATED_MARKETS.iter().map(|m| m.label).collect();
        assert_eq!(
            labels,
            vec![
                "SOL/USDC",
                "SOL/USDT",
                "JUP/SOL",
                "WBTC/SOL",
                "ZEC/SOL",
                "ANT/USDC",
                "NVDAx/SOL",
                "WSOL/PUMP"
            ]
        );
        // Every mint must be a catalogued major (no invented addresses).
        for market in CURATED_MARKETS {
            assert!(majors::is_major_mint(&market.mint_a), "{}", market.label);
            assert!(majors::is_major_mint(&market.mint_b), "{}", market.label);
            assert_ne!(market.mint_a, market.mint_b, "{}", market.label);
        }
        // JUP is JUPyiwrY…, not JitoSOL's J1toso1u… .
        let jup = CURATED_MARKETS
            .iter()
            .find(|m| m.label == "JUP/SOL")
            .expect("JUP/SOL present");
        assert_eq!(jup.mint_a, majors::JUP.mint);
        assert_ne!(jup.mint_a, majors::JITOSOL.mint);
    }

    #[test]
    fn funnel_is_total_and_typed_for_undiscovered_and_disconnected_markets() {
        let sol = majors::WSOL.mint;
        let usdc = majors::USDC.mint;
        let pools = vec![pool(Pubkey::new_unique(), sol, usdc)];
        let funnels =
            build_market_funnels(&pools, &[], &[], &HashSet::new(), &HashSet::new(), true);
        assert_eq!(funnels.len(), 8);
        let by_label: std::collections::HashMap<&str, &Value> = funnels
            .iter()
            .map(|f| (f["market"].as_str().expect("label"), f))
            .collect();
        // SOL/USDC pool exists but feeds no route.
        assert_eq!(
            by_label["SOL/USDC"]["final_state"],
            "route_graph_disconnected"
        );
        assert_eq!(by_label["SOL/USDC"]["pools_discovered"], 1);
        // ZEC/SOL has no pool at all in this inventory.
        assert_eq!(
            by_label["ZEC/SOL"]["final_state"],
            "no_supported_pool_discovered"
        );
        assert_eq!(by_label["ZEC/SOL"]["exact_quote_completed"], false);
    }

    #[test]
    fn deferred_reasons_are_typed_not_string_soup() {
        assert_eq!(
            deferred_subreason("live account state is uncertain (x); RPC recovery is required"),
            "ws_uncertainty_deferred"
        );
        assert_eq!(
            deferred_subreason("snapshot stale at min_context_slot=42"),
            "stale_snapshot_deferred"
        );
        assert_eq!(
            deferred_subreason("all HTTP snapshot providers are cooling down"),
            "provider_cooldown_deferred"
        );
        assert_eq!(
            deferred_subreason("token_transfer_hook present"),
            "unsupported_token_extension"
        );
        assert_eq!(
            deferred_subreason("something else"),
            "quote_failure_deferred"
        );
    }
}
