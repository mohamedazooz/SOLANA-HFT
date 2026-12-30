//! Scanner orchestration entry point (`run`) and its supporting groups:
//! reporting, dead-pool quarantine, configuration, quote workers, WebSocket
//! shard bookkeeping, and route-support helpers.

mod config;
mod dead_pool;
mod entry;
mod lifecycle;
mod quote_workers;
mod report;
mod route_support;
mod scheduler;
mod ws;

#[allow(unused_imports)]
pub(super) use config::{
    classify_recovery_failure, recovery_probe_plan, sanitize_recovery_error, RecoveryFailureClass,
};
#[allow(unused_imports)]
pub(super) use dead_pool::{
    candidate_dead_pool_retry_at, dead_pool_pubkey_from_reason, is_dead_pool_rejection_code,
};
#[allow(unused_imports)]
pub(super) use report::discovery_funnel_counts;
#[allow(unused_imports)]
pub(super) use ws::{
    confirmed_ws_keys_for_shards, speculative_background_watch_limit,
    speculative_pool_watch_subscription_limit, wait_for_ws_shard_confirmations,
};

pub use entry::run;

#[cfg(test)]
use config::{
    configured_parallel_reeval_workers, configured_ws_account_budget,
    configured_ws_connection_limit, configured_ws_subscription_limit,
    feed_set_ready_for_quote_drain, final_drain_timeout_seconds_from_value,
    quote_queue_capacity_from_value, should_recover_account_store, targeted_mainnet_inventory_mode,
    ws_connection_capacity_available, ws_feed_set_is_healthy, DEFAULT_SCAN_WS_MAX_CONNECTIONS,
    MAX_SCAN_WS_MAX_CONNECTIONS,
};
#[cfg(test)]
use quote_workers::{
    bump_route_revisions, has_atomic_exact_quote, has_atomic_snapshot_check,
    invalidate_route_evaluations, invalidate_route_evaluations_for_update,
    order_candidate_batch_results, queue_post_deadline_retry, quote_result_freshness,
    quote_result_is_current, record_route_update_slots, route_quote_covers_update,
    QuoteResultFreshness,
};
#[cfg(test)]
use report::{positive_cost_coverage_counts, route_rejection_reason};
#[cfg(test)]
use ws::{
    confirmed_pool_universe_watch_key_count, confirmed_ws_subscription_keys,
    release_unused_route_dependencies, route_monitor_dependencies_accepted,
    shift_ws_shard_indices_after_removal, try_queue_ws_account_key,
};

#[cfg(test)]
mod quote_revision_tests {
    use super::{
        bump_route_revisions, has_atomic_exact_quote, has_atomic_snapshot_check,
        invalidate_route_evaluations, invalidate_route_evaluations_for_update,
        queue_post_deadline_retry, quote_queue_capacity_from_value, quote_result_freshness,
        quote_result_is_current, record_route_update_slots, route_quote_covers_update,
        QuoteResultFreshness,
    };
    use serde_json::json;
    use std::collections::{BTreeSet, HashSet};

    #[test]
    fn quote_queue_capacity_defaults_well_above_worker_count_and_clamps() {
        // Regression: capacity was workers*2 = 4, which starved 2 workers
        // behind multi-second RPC quotes and capped runs at a handful of
        // submitted jobs. The default must be far deeper than the worker
        // count, with configured values clamped to a sane bound.
        assert_eq!(quote_queue_capacity_from_value(None), 128);
        assert_eq!(quote_queue_capacity_from_value(Some("")), 128);
        assert_eq!(quote_queue_capacity_from_value(Some("32")), 32);
        assert_eq!(quote_queue_capacity_from_value(Some("1")), 8);
        assert_eq!(quote_queue_capacity_from_value(Some("999999")), 4096);
        assert_eq!(quote_queue_capacity_from_value(Some("bogus")), 128);
    }

    #[test]
    fn atomic_route_check_metrics_count_only_coherent_latest_snapshots() {
        let coherent_quote = json!({
            "all_quote_accounts_same_slot": true,
            "exact_quote_attempted": true
        });
        let coherent_early_reject = json!({
            "all_quote_accounts_same_slot": true,
            "exact_quote_attempted": false
        });
        let incoherent = json!({
            "all_quote_accounts_same_slot": false,
            "exact_quote_attempted": true
        });
        let rejected_before_snapshot = json!({"status": "quote_rejected"});

        assert!(has_atomic_snapshot_check(&coherent_quote));
        assert!(has_atomic_snapshot_check(&coherent_early_reject));
        assert!(!has_atomic_snapshot_check(&incoherent));
        assert!(!has_atomic_snapshot_check(&rejected_before_snapshot));
        assert!(has_atomic_exact_quote(&coherent_quote));
        assert!(!has_atomic_exact_quote(&coherent_early_reject));
        assert!(!has_atomic_exact_quote(&incoherent));
    }

    #[test]
    fn quote_results_are_accepted_only_for_the_current_route_revision() {
        let revisions = [4u64, 9, 12];
        assert!(quote_result_is_current(&revisions, 1, 9));
        assert!(!quote_result_is_current(&revisions, 1, 8));
        assert!(!quote_result_is_current(&revisions, 3, 0));
    }

    #[test]
    fn updates_invalidate_only_affected_route_revisions() {
        let mut revisions = vec![0u64; 4];
        bump_route_revisions([1usize, 3, 3], &mut revisions);
        assert_eq!(revisions, vec![0, 1, 0, 2]);
    }

    #[test]
    fn changed_revision_accepts_only_a_newer_coherent_snapshot() {
        let revisions = [4u64];
        let latest_slots = [482_500_020u64];

        assert_eq!(
            quote_result_freshness(
                &revisions,
                &latest_slots,
                0,
                3,
                Some(482_500_021),
                Some(true)
            ),
            Some(QuoteResultFreshness::NewerCoherentSnapshot)
        );
        for (slot, coherent) in [
            (Some(482_500_020), Some(true)),
            (Some(482_500_019), Some(true)),
            (Some(482_500_021), Some(false)),
            (None, Some(true)),
            (Some(482_500_021), None),
        ] {
            assert_eq!(
                quote_result_freshness(&revisions, &latest_slots, 0, 3, slot, coherent),
                None
            );
        }
    }

    #[test]
    fn unchanged_revision_accepts_non_slot_quote_rejections() {
        let revisions = [4u64];
        let latest_slots = [482_500_020u64];
        assert_eq!(
            quote_result_freshness(&revisions, &latest_slots, 0, 4, None, None),
            Some(QuoteResultFreshness::CurrentRevision)
        );
    }

    #[test]
    fn route_dependency_slots_are_monotonic_and_route_scoped() {
        let mut slots = vec![0u64; 4];
        record_route_update_slots([1usize, 3, 3], 482_500_020, &mut slots);
        record_route_update_slots([1usize, 2], 482_500_018, &mut slots);
        record_route_update_slots([3usize], 482_500_025, &mut slots);
        assert_eq!(slots, vec![0, 482_500_020, 482_500_018, 482_500_025]);
    }

    #[test]
    fn delayed_ws_update_preserves_a_strictly_newer_coherent_quote() {
        let mut evaluations = vec![json!({
            "status": "no_positive_size_after_modeled_costs",
            "net_profit_raw": "-5125",
            "quote_slot": 482_500_960,
            "all_quote_accounts_same_slot": true
        })];

        let refresh = invalidate_route_evaluations_for_update(
            &mut evaluations,
            [0usize],
            482_500_950,
            "websocket_account_update",
        );

        assert!(refresh.is_empty());
        assert!(route_quote_covers_update(&evaluations[0], 482_500_950));
        assert_eq!(
            evaluations[0]["status"],
            "no_positive_size_after_modeled_costs"
        );
        assert_eq!(evaluations[0]["net_profit_raw"], "-5125");
    }

    #[test]
    fn unknown_update_slot_zero_never_counts_as_covered() {
        // Slot 0 means no dependency update was observed (unknown), not
        // coverage: a coherent quote must not be preserved as "covering"
        // an unknown update at watch cutoff.
        let evaluation = json!({
            "status": "no_positive_size_after_modeled_costs",
            "quote_slot": 482_500_960,
            "all_quote_accounts_same_slot": true
        });
        assert!(!route_quote_covers_update(&evaluation, 0));
        assert!(route_quote_covers_update(&evaluation, 482_500_950));
    }

    #[test]
    fn same_or_newer_ws_update_invalidates_the_saved_quote() {
        for update_slot in [482_500_960u64, 482_500_961] {
            let mut evaluations = vec![json!({
                "status": "no_positive_size_after_modeled_costs",
                "net_profit_raw": "-5125",
                "quote_slot": 482_500_960,
                "all_quote_accounts_same_slot": true
            })];

            let refresh = invalidate_route_evaluations_for_update(
                &mut evaluations,
                [0usize],
                update_slot,
                "websocket_account_update",
            );

            assert_eq!(refresh, vec![0]);
            assert_eq!(evaluations[0]["status"], "awaiting_exact_quote");
            assert!(evaluations[0].get("net_profit_raw").is_none());
        }
    }

    #[test]
    fn incoherent_or_slotless_quotes_are_invalidated_even_by_delayed_updates() {
        for evaluation in [
            json!({
                "status": "no_positive_size_after_modeled_costs",
                "quote_slot": 482_500_999,
                "all_quote_accounts_same_slot": false
            }),
            json!({
                "status": "no_positive_size_after_modeled_costs",
                "quote_slot": null,
                "all_quote_accounts_same_slot": true
            }),
        ] {
            let mut evaluations = vec![evaluation];
            let refresh = invalidate_route_evaluations_for_update(
                &mut evaluations,
                [0usize],
                482_500_950,
                "websocket_account_update",
            );
            assert_eq!(refresh, vec![0]);
            assert_eq!(evaluations[0]["status"], "awaiting_exact_quote");
        }
    }

    #[test]
    fn route_revision_saturates_without_wrapping_to_an_old_quote() {
        let mut revisions = vec![u64::MAX];
        bump_route_revisions([0usize], &mut revisions);
        assert_eq!(revisions, vec![u64::MAX]);
    }

    #[test]
    fn out_of_range_route_updates_do_not_mutate_other_revisions() {
        let mut revisions = vec![4u64, 8];
        bump_route_revisions([usize::MAX, 1], &mut revisions);
        assert_eq!(revisions, vec![4, 9]);
    }

    #[test]
    fn post_deadline_retry_is_scheduled_at_most_once_per_route() {
        let mut attempted = HashSet::new();
        let mut retries = BTreeSet::new();

        assert!(queue_post_deadline_retry(7, &mut attempted, &mut retries));
        assert!(!queue_post_deadline_retry(7, &mut attempted, &mut retries));
        assert_eq!(retries, BTreeSet::from([7usize]));
        assert_eq!(attempted, HashSet::from([7usize]));
    }

    #[test]
    fn websocket_invalidation_removes_stale_profit_from_current_status() {
        let mut evaluations = vec![json!({
            "status": "positive_after_all_costs",
            "net_profit_raw": "12000",
            "best_evaluated_loan_amount_raw": "5000000",
            "quote_slot": 482554000,
            "timestamp_unix_ns": 123456
        })];

        invalidate_route_evaluations(&mut evaluations, [0usize], "websocket_account_update");
        let current = &evaluations[0];
        assert_eq!(current["status"], "awaiting_exact_quote");
        assert_eq!(current["reason"], "websocket_account_update");
        assert_eq!(
            current["stale_previous_quote"]["status"],
            "positive_after_all_costs"
        );
        assert_eq!(current["stale_previous_quote"]["net_profit_raw"], "12000");
        assert!(current.get("net_profit_raw").is_none());

        invalidate_route_evaluations(
            &mut evaluations,
            [0usize],
            "second_update_must_not_overwrite_first_stale_quote",
        );
        assert_eq!(
            evaluations[0]["stale_previous_quote"]["net_profit_raw"],
            "12000"
        );
    }

    #[test]
    fn invalidating_awaiting_or_missing_routes_is_idempotent_and_safe() {
        let mut evaluations = vec![json!({"status":"awaiting_exact_quote"})];
        invalidate_route_evaluations(&mut evaluations, [0usize, 1], "test_update");
        assert_eq!(evaluations[0]["status"], "awaiting_exact_quote");
        assert_eq!(evaluations.len(), 1);
    }
}

#[cfg(test)]
mod route_queue_tests {
    use super::{
        configured_parallel_reeval_workers, configured_ws_account_budget,
        configured_ws_connection_limit, configured_ws_subscription_limit,
        confirmed_pool_universe_watch_key_count, confirmed_ws_subscription_keys,
        feed_set_ready_for_quote_drain, final_drain_timeout_seconds_from_value,
        order_candidate_batch_results, positive_cost_coverage_counts,
        release_unused_route_dependencies, route_monitor_dependencies_accepted,
        route_rejection_reason, shift_ws_shard_indices_after_removal, should_recover_account_store,
        targeted_mainnet_inventory_mode, try_queue_ws_account_key,
        ws_connection_capacity_available, ws_feed_set_is_healthy, DEFAULT_SCAN_WS_MAX_CONNECTIONS,
        MAX_SCAN_WS_MAX_CONNECTIONS,
    };
    use solana_sdk::pubkey::Pubkey;
    use std::collections::{HashMap, HashSet};

    #[test]
    fn positive_cost_coverage_counts_status_family_and_explicit_cost_completeness() {
        let evaluations = vec![
            serde_json::json!({
                "status": "positive_candidate_requires_simulation",
                "costs_complete": true
            }),
            serde_json::json!({
                "status": "positive_route_requires_simulation",
                "costs_complete": true
            }),
            serde_json::json!({
                "status": "positive_estimate_costs_incomplete",
                "costs_complete": false
            }),
            serde_json::json!({"status": "positive_new_status_without_cost_metadata"}),
            serde_json::json!({
                "status": "no_positive_size_after_modeled_costs",
                "costs_complete": true
            }),
            serde_json::json!({"status": "quote_rejected", "costs_complete": false}),
        ];

        assert_eq!(positive_cost_coverage_counts(&evaluations), (2, 2));
    }

    #[test]
    fn stale_route_dependencies_release_only_when_unshared_and_not_pool_watched() {
        let obsolete = Pubkey::new_unique();
        let shared = Pubkey::new_unique();
        let pool_watched = Pubkey::new_unique();
        let previous = [obsolete, shared, pool_watched].into_iter().collect();
        let next = HashSet::new();
        let mut account_routes = HashMap::from([
            (obsolete, vec![1]),
            (shared, vec![0, 1]),
            (pool_watched, vec![1]),
        ]);
        let pool_universe_watch_keys = [pool_watched].into_iter().collect();

        let releasable = release_unused_route_dependencies(
            1,
            &previous,
            &next,
            &mut account_routes,
            &pool_universe_watch_keys,
        );

        assert_eq!(releasable, vec![obsolete]);
        assert!(!account_routes.contains_key(&obsolete));
        assert_eq!(account_routes.get(&shared), Some(&vec![0]));
        assert!(!account_routes.contains_key(&pool_watched));
    }

    #[test]
    fn websocket_connection_limit_defaults_and_rejects_invalid_values() {
        assert_eq!(
            configured_ws_connection_limit(None),
            Ok(DEFAULT_SCAN_WS_MAX_CONNECTIONS)
        );
        assert_eq!(configured_ws_connection_limit(Some("1")), Ok(1));
        assert_eq!(
            configured_ws_connection_limit(Some("128")),
            Ok(MAX_SCAN_WS_MAX_CONNECTIONS)
        );
        assert!(configured_ws_connection_limit(Some("0")).is_err());
        assert!(configured_ws_connection_limit(Some("129")).is_err());
        assert!(configured_ws_connection_limit(Some("unlimited")).is_err());
    }

    #[test]
    fn websocket_connection_capacity_is_enforced_for_new_shards() {
        assert!(ws_connection_capacity_available(0, 1));
        assert!(ws_connection_capacity_available(2, 3));
        assert!(!ws_connection_capacity_available(3, 3));
        assert!(!ws_connection_capacity_available(4, 3));
        assert!(!ws_connection_capacity_available(0, 0));
    }

    #[test]
    fn websocket_account_budget_is_capped_by_connection_and_shard_capacity() {
        assert_eq!(configured_ws_account_budget(Some("1200"), 120, 4), 480);
        assert_eq!(configured_ws_account_budget(Some("300"), 120, 4), 300);
        assert_eq!(configured_ws_account_budget(Some("1200"), 120, 0), 0);
        assert_eq!(configured_ws_account_budget(None, 120, 4), 320);
        assert_eq!(configured_ws_account_budget(Some("invalid"), 120, 4), 320);
    }

    #[test]
    fn route_monitor_completion_is_recomputed_after_dynamic_dependencies_are_admitted() {
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let required = HashSet::from([first, second]);
        let mut accepted = HashSet::from([first]);

        assert!(!route_monitor_dependencies_accepted(&required, &accepted));
        // A quote discovers a new tick/bin account and the WS subscription is
        // accepted. Completion must be recomputed after this admission step.
        accepted.insert(second);
        assert!(route_monitor_dependencies_accepted(&required, &accepted));
        assert!(!route_monitor_dependencies_accepted(
            &HashSet::new(),
            &accepted
        ));
    }

    #[test]
    fn removing_an_empty_websocket_shard_reindexes_later_shards() {
        let first = Pubkey::new_unique();
        let later_a = Pubkey::new_unique();
        let later_b = Pubkey::new_unique();
        let mut shard_by_key = HashMap::from([(first, 0), (later_a, 2), (later_b, 4)]);

        shift_ws_shard_indices_after_removal(1, &mut shard_by_key);

        assert_eq!(shard_by_key.get(&first), Some(&0));
        assert_eq!(shard_by_key.get(&later_a), Some(&1));
        assert_eq!(shard_by_key.get(&later_b), Some(&3));
    }

    #[test]
    fn targeted_mainnet_inventory_mode_is_explicit_and_fails_closed() {
        assert!(targeted_mainnet_inventory_mode("mainnet-beta", Some("targeted")).unwrap());
        assert!(!targeted_mainnet_inventory_mode("mainnet-beta", None).unwrap());
        assert!(!targeted_mainnet_inventory_mode("mainnet-beta", Some("full")).unwrap());
        assert!(!targeted_mainnet_inventory_mode("mainnet-beta", Some("onchain")).unwrap());
        assert!(targeted_mainnet_inventory_mode("devnet", Some("targeted")).is_err());
        assert!(targeted_mainnet_inventory_mode("mainnet-beta", Some("unknown")).is_err());
    }

    #[test]
    fn final_route_rejection_reason_uses_explicit_and_simulation_reasons() {
        let no_positive = serde_json::json!({
            "status": "no_positive_size_after_modeled_costs",
            "rejection_reason": "no_evaluated_loan_size_has_positive_profit_after_modeled_costs"
        });
        assert_eq!(
            route_rejection_reason(&no_positive).as_deref(),
            Some("no_evaluated_loan_size_has_positive_profit_after_modeled_costs")
        );

        let quote_rejected = serde_json::json!({
            "status": "quote_rejected",
            "simulation": {"reason": "rpc account unavailable"}
        });
        assert_eq!(
            route_rejection_reason(&quote_rejected).as_deref(),
            Some("rpc account unavailable")
        );

        let positive = serde_json::json!({"status": "positive_candidate_requires_simulation"});
        let awaiting = serde_json::json!({"status": "awaiting_exact_quote"});
        assert_eq!(route_rejection_reason(&positive), None);
        assert_eq!(route_rejection_reason(&awaiting), None);
    }

    #[test]
    fn positive_cost_coverage_is_derived_from_costs_complete_not_status_names() {
        let evaluations = vec![
            serde_json::json!({
                "status": "positive_candidate_requires_simulation",
                "costs_complete": true
            }),
            serde_json::json!({
                "status": "positive_estimate_costs_incomplete",
                "costs_complete": false
            }),
            serde_json::json!({
                "status": "positive_future_status",
                "costs_complete": true
            }),
            serde_json::json!({
                "status": "positive_missing_cost_metadata"
            }),
            serde_json::json!({
                "status": "quote_rejected",
                "costs_complete": true
            }),
        ];
        assert_eq!(positive_cost_coverage_counts(&evaluations), (2, 2));
    }

    #[test]
    fn parallel_reevaluation_workers_are_bounded_and_default_to_two() {
        assert_eq!(configured_parallel_reeval_workers(None), 2);
        assert_eq!(configured_parallel_reeval_workers(Some("")), 2);
        assert_eq!(configured_parallel_reeval_workers(Some("invalid")), 2);
        assert_eq!(configured_parallel_reeval_workers(Some("0")), 1);
        assert_eq!(configured_parallel_reeval_workers(Some("3")), 3);
        assert_eq!(configured_parallel_reeval_workers(Some("99")), 8);
    }

    #[test]
    fn parallel_quote_results_restore_original_queue_order() {
        let results = order_candidate_batch_results(vec![
            (2, 30, serde_json::json!({ "route": 30 }), 300),
            (0, 10, serde_json::json!({ "route": 10 }), 100),
            (1, 20, serde_json::json!({ "route": 20 }), 200),
        ]);

        assert_eq!(
            results
                .iter()
                .map(|(route, _, _)| *route)
                .collect::<Vec<_>>(),
            vec![10, 20, 30]
        );
        assert_eq!(
            results
                .iter()
                .map(|(_, _, duration)| *duration)
                .collect::<Vec<_>>(),
            vec![100, 200, 300]
        );
    }

    #[test]
    fn final_http_drain_timeout_is_configurable_and_bounded() {
        assert_eq!(final_drain_timeout_seconds_from_value(None), 300);
        assert_eq!(final_drain_timeout_seconds_from_value(Some("600")), 600);
        assert_eq!(final_drain_timeout_seconds_from_value(Some("1")), 30);
        assert_eq!(final_drain_timeout_seconds_from_value(Some("99999")), 1_800);
        assert_eq!(final_drain_timeout_seconds_from_value(Some("invalid")), 300);
    }

    #[test]
    fn account_store_recovery_is_gated_on_uncertainty_alone() {
        // Partial recovery: an uncertain store attempts HTTP watermark
        // recovery immediately, without waiting for all WS shards /
        // subscriptions to be healthy+confirmed (the previous rule froze
        // recovery behind the slowest reconnect during the watch window).
        assert!(should_recover_account_store(true));
        assert!(!should_recover_account_store(false));
    }

    #[test]
    fn quote_drain_readiness_requires_every_live_subscription() {
        assert!(feed_set_ready_for_quote_drain(4, true, true));
        assert!(!feed_set_ready_for_quote_drain(4, true, false));
        assert!(!feed_set_ready_for_quote_drain(4, false, true));
        assert!(!feed_set_ready_for_quote_drain(0, true, true));
    }

    #[test]
    fn websocket_feed_set_requires_a_real_healthy_shard() {
        assert!(!ws_feed_set_is_healthy(0, true));
        assert!(!ws_feed_set_is_healthy(0, false));
        assert!(ws_feed_set_is_healthy(1, true));
        assert!(!ws_feed_set_is_healthy(1, false));
    }

    #[test]
    fn websocket_subscription_limit_is_opt_in_and_validated() {
        assert_eq!(configured_ws_subscription_limit(None).unwrap(), 0);
        assert_eq!(configured_ws_subscription_limit(Some("")).unwrap(), 0);
        assert_eq!(configured_ws_subscription_limit(Some("100")).unwrap(), 100);
        assert!(configured_ws_subscription_limit(Some("invalid")).is_err());
    }

    #[test]
    fn websocket_subscription_queue_deduplicates_and_enforces_cap() {
        let first = Pubkey::new_unique();
        let second = Pubkey::new_unique();
        let mut queue = Vec::new();
        let mut seen = HashSet::new();

        assert!(try_queue_ws_account_key(first, &mut queue, &mut seen, 1));
        assert!(try_queue_ws_account_key(first, &mut queue, &mut seen, 1));
        assert!(!try_queue_ws_account_key(second, &mut queue, &mut seen, 1));
        assert_eq!(queue, vec![first]);
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn pool_watch_coverage_counts_healthy_shards_independently() {
        let keys = (0..5).map(|_| Pubkey::new_unique()).collect::<Vec<_>>();
        let healthy = confirmed_ws_subscription_keys(&keys, &[(true, 2), (false, 2), (true, 1)]);
        let pool_watch_keys = [keys[0], keys[2], keys[4]]
            .into_iter()
            .collect::<HashSet<_>>();

        assert_eq!(
            confirmed_pool_universe_watch_key_count(&pool_watch_keys, &healthy),
            2
        );
    }

    #[test]
    fn websocket_confirmed_keys_only_include_healthy_confirmed_shard_ranges() {
        let keys = (0..5).map(|_| Pubkey::new_unique()).collect::<Vec<_>>();
        let confirmed = confirmed_ws_subscription_keys(&keys, &[(true, 2), (false, 2), (true, 1)]);

        assert_eq!(confirmed.len(), 3);
        assert!(confirmed.contains(&keys[0]));
        assert!(confirmed.contains(&keys[1]));
        assert!(!confirmed.contains(&keys[2]));
        assert!(!confirmed.contains(&keys[3]));
        assert!(confirmed.contains(&keys[4]));
    }
}
