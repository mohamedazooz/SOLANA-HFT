"""Phase 21 artifact extraction from the 3 shadow run reports + event logs."""
import json
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ART = ROOT / "artifacts" / "phase21-market-coverage-20261231"
RUNS = ["runA-curated", "runB-targeted", "runC-targeted"]


def i128(v):
    if v is None:
        return None
    if isinstance(v, int):
        return v
    try:
        return int(str(v))
    except ValueError:
        return None


def dump(name, payload):
    (ART / name).write_text(json.dumps(payload, indent=2, default=str) + "\n", encoding="utf-8")
    print("wrote", name)


per_run = {}
all_events = []
for run in RUNS:
    report = json.loads((ART / f"{run}-report.json").read_text(encoding="utf-8"))
    evs = report.get("exact_quote_evaluations") or []
    completed = [e for e in evs if e.get("gross_profit_raw") is not None]
    fee_complete = [e for e in completed if e.get("costs_complete")]
    gross_vals = [(i128(e.get("gross_profit_raw")), e) for e in completed]
    net_vals = [
        (i128(e.get("net_profit_raw")), e)
        for e in fee_complete
        if i128(e.get("net_profit_raw")) is not None
    ]
    loans = Counter(str(e.get("loan_amount_raw")) for e in completed)
    events = []
    ev_path = ART / f"{run}-opportunity_events.jsonl"
    if ev_path.exists():
        for line in ev_path.read_text(encoding="utf-8", errors="ignore").splitlines():
            line = line.strip()
            if line:
                try:
                    events.append(json.loads(line))
                except json.JSONDecodeError:
                    pass
    all_events.extend(events)
    kinds = Counter(e.get("kind") for e in events)
    ids_by_kind = {}
    for kind in ("candidate_enqueued", "candidate_dispatched", "exact_quote_completed"):
        ids_by_kind[kind] = {
            e.get("opportunity_id") for e in events if e.get("kind") == kind
        }
    joined = ids_by_kind["candidate_enqueued"] & ids_by_kind["candidate_dispatched"] & ids_by_kind["exact_quote_completed"]
    dispatched_ids = ids_by_kind["candidate_dispatched"]
    completed_ids = ids_by_kind["exact_quote_completed"]
    rec = report.get("opportunity_recorder") or {}
    # exact_output / optimized loan presence among completed events (recorder key fix proof)
    completed_events = [e for e in events if e.get("kind") == "exact_quote_completed"]
    per_run[run] = {
        "simulation_enabled": report.get("simulation_enabled"),
        "cluster": report.get("cluster"),
        "monitored_pool_count": report.get("monitored_pool_count"),
        "discovered_pool_count": report.get("discovered_pool_count"),
        "candidate_route_count": report.get("candidate_route_count"),
        "route_candidate_limit_reached": report.get("route_candidate_limit_reached"),
        "route_discovery_accounting": report.get("route_discovery_accounting"),
        "discovery_funnel": report.get("discovery_funnel"),
        "exact_evaluated_route_count": report.get("exact_evaluated_route_count"),
        "completed_quotes_latest_per_route": len(completed),
        "fee_complete_latest_per_route": len(fee_complete),
        "gross_positive_latest": sum(1 for v, _ in gross_vals if v is not None and v > 0),
        "best_gross_raw": max((v for v, _ in gross_vals if v is not None), default=None),
        "best_fee_complete_net_raw": max((v for v, _ in net_vals if v is not None), default=None),
        "loan_amount_distribution_latest": dict(loans),
        "candidate_lifecycle": report.get("candidate_lifecycle"),
        "quote_scheduler_summary": (
            (report.get("route_quote_scheduling") or {}).get("scheduler")
            or report.get("quote_scheduler")
        ),
        "quote_queue_wait_us": {
            "p50": report.get("quote_queue_wait_p50_us"),
            "p95": report.get("quote_queue_wait_p95_us"),
            "p99": report.get("quote_queue_wait_p99_us"),
        },
        "quote_scheduler_wait_us": {
            "p50": report.get("quote_scheduler_wait_p50_us"),
            "p95": report.get("quote_scheduler_wait_p95_us"),
            "p99": report.get("quote_scheduler_wait_p99_us"),
        },
        "fee_complete_completed_events": sum(
            1
            for e in events
            if e.get("kind") == "exact_quote_completed"
            and (e.get("fee_breakdown") or {}).get("costs_complete")
        ),
        "priority_fee_telemetry": report.get("priority_fee_telemetry"),
        "targeted_account_recovery": report.get("targeted_account_recovery"),
        "negative_account_cache": report.get("negative_account_cache"),
        "phase8_metrics": report.get("phase8_immutable_snapshot_metrics"),
        "opportunity_recorder": rec,
        "opportunity_replay": report.get("opportunity_replay"),
        "route_funnel_by_hop": report.get("route_funnel_by_hop_count"),
        "final_unique_route_status_counts": report.get("final_unique_route_status_counts"),
        "events_total": len(events),
        "events_by_kind": dict(kinds),
        "opportunity_id_join_all3": len(joined),
        "opportunity_id_dispatched_and_completed": len(dispatched_ids & completed_ids),
        "completed_events_with_exact_output": sum(
            1 for e in completed_events if e.get("exact_output_raw") is not None
        ),
        "completed_events_with_optimized_loan": sum(
            1 for e in completed_events if e.get("optimized_loan_raw") is not None
        ),
        "completed_events_total": len(completed_events),
        "snapshot_slot_skew_values": sorted(
            {e.get("snapshot_slot_skew") for e in evs if e.get("snapshot_slot_skew") is not None}
        ),
    }

# Combined lifecycle replay file (deliverable)
with open(ART / "candidate_lifecycle.jsonl", "w", encoding="utf-8") as fh:
    for e in all_events:
        fh.write(json.dumps(e, default=str) + "\n")
print("wrote candidate_lifecycle.jsonl events=", len(all_events))

dump("run_summary.json", per_run)

# Pair distribution + route search accounting (aggregated)
pair_dist = {}
route_acct = {}
for run, data in per_run.items():
    acct = data.get("route_discovery_accounting") or {}
    pair_dist[run] = {
        "pools_input": acct.get("pools_input"),
        "pools_in_graph": acct.get("pools_in_graph"),
        "pairs_in_graph": acct.get("pairs_in_graph"),
        "distinct_first_pairs_with_routes": acct.get("distinct_first_pairs"),
        "top_first_pair_route_counts": acct.get("top_first_pair_route_counts"),
        "hop_dex_appearances": acct.get("hop_dex_appearances"),
        "monitored_pool_count": data.get("monitored_pool_count"),
    }
    route_acct[run] = {
        "routes_2hop_raw": acct.get("routes_2hop_raw"),
        "routes_3hop_raw": acct.get("routes_3hop_raw"),
        "candidates_output": acct.get("candidates_output"),
        "candidate_route_count_after_screen": data.get("candidate_route_count"),
        "limit_reached": acct.get("limit_reached"),
        "truncation_reasons": acct.get("truncation_reasons"),
    }
dump("pair_discovery_distribution.json", pair_dist)
dump("route_search_accounting.json", route_acct)

# Pool readiness funnel (best available: discovery funnel + negative cache classes)
readiness = {}
for run, data in per_run.items():
    neg = data.get("negative_account_cache") or {}
    readiness[run] = {
        "discovery_funnel": data.get("discovery_funnel"),
        "negative_account_cache": neg,
        "targeted_account_recovery": data.get("targeted_account_recovery"),
    }
dump("pool_readiness_funnel.json", readiness)
dump("pda_readiness.json", readiness)

# Scheduler fairness + latency
sched_fair = {}
sched_lat = {}
for run, data in per_run.items():
    s = data.get("quote_scheduler_summary") or {}
    sched_fair[run] = {
        k: s.get(k)
        for k in (
            "pending",
            "in_flight",
            "dispatched_total",
            "dispatch_hop_window_len",
            "dispatch_hop_window_3hop",
            "penalized_routes_count",
            "evicted_expired_total",
            "expired_total",
            "coalesced_total",
            "full_total",
        )
    }
    sched_lat[run] = {
        "queue_wait_us": data.get("quote_queue_wait_us"),
        "scheduler_wait_us": data.get("quote_scheduler_wait_us"),
        "by_hop": s.get("scheduler_wait_by_hop_us") if isinstance(s, dict) else None,
        "by_tier": s.get("scheduler_wait_by_tier_us") if isinstance(s, dict) else None,
        "route_quote_scheduling": s,
    }
dump("scheduler_fairness.json", sched_fair)
dump("scheduler_latency.json", sched_lat)

# Fee oracle metrics + sizing + profit reconstruction aggregates
fee_metrics = {}
sizing_val = {}
profit_recon = {}
for run, data in per_run.items():
    fee_metrics[run] = data.get("priority_fee_telemetry")
    sizing_val[run] = {
        "loan_amount_distribution_latest_per_route": data.get("loan_amount_distribution_latest"),
        "note": "per-candidate evaluation_budget/selection_reason are emitted by the sizing layer; see report final report for code-level evidence",
    }
    profit_recon[run] = {
        "completed_latest": data.get("completed_quotes_latest_per_route"),
        "fee_complete_latest": data.get("fee_complete_latest_per_route"),
        "gross_positive_latest": data.get("gross_positive_latest"),
        "best_gross_raw": data.get("best_gross_raw"),
        "best_fee_complete_net_raw": data.get("best_fee_complete_net_raw"),
        "completed_events": data.get("completed_events_total"),
        "completed_events_with_exact_output": data.get("completed_events_with_exact_output"),
    }
dump("fee_oracle_metrics.json", fee_metrics)
dump("sizing_validation.json", sizing_val)
dump("profit_reconstruction.json", profit_recon)

# Missed opportunities: enqueued routes never dispatched per run (event-derived)
missed = {}
for run in RUNS:
    data = per_run[run]
    enq = data.get("events_by_kind", {}).get("candidate_enqueued", 0)
    disp = data.get("events_by_kind", {}).get("candidate_dispatched", 0)
    missed[run] = {
        "enqueued_events": enq,
        "dispatched_events": disp,
        "note": "event counts include re-enqueues per revision; unique-route never-dispatched counts are in candidate_lifecycle/final_unique_route_status_counts of run_summary.json",
        "final_unique_route_status_counts": data.get("final_unique_route_status_counts"),
        "replay": data.get("opportunity_replay"),
    }
dump("missed_opportunities.json", missed)

# Phase 20 vs Phase 21 comparison (Phase 20 baseline values from PHASE-20 reports)
def agg(key):
    return {run: per_run[run].get(key) for run in RUNS}


comparison = {
    "phase20_baseline": {
        "monitored_pools": 9258,
        "raw_dfs_routes": 265,
        "unique_pools_screened": 270,
        "pools_screened_pct": 2.9,
        "post_spot_candidates_B_C": [143, 134],
        "never_dispatched_unique": "179/288 (62.2%)",
        "stale_discards_missing_account": "71/88",
        "completed_quotes": 44,
        "fee_complete_quotes": 15,
        "cold_fee_misses": "25/44 (56.8%)",
        "quotes_at_min_loan_1m": "40/44",
        "gross_positive": 0,
        "opportunity_id_join": "0/44",
        "exact_output_recorded": "0/44",
    },
    "phase21": {
        "route_discovery_accounting": {r: per_run[r].get("route_discovery_accounting") for r in RUNS},
        "monitored_pool_count": agg("monitored_pool_count"),
        "candidate_route_count": agg("candidate_route_count"),
        "completed_quotes_latest_per_route": agg("completed_quotes_latest_per_route"),
        "fee_complete_latest_per_route": agg("fee_complete_latest_per_route"),
        "gross_positive_latest": agg("gross_positive_latest"),
        "best_gross_raw": agg("best_gross_raw"),
        "best_fee_complete_net_raw": agg("best_fee_complete_net_raw"),
        "opportunity_id_join_all3": agg("opportunity_id_join_all3"),
        "completed_events_with_exact_output": agg("completed_events_with_exact_output"),
        "completed_events_total": agg("completed_events_total"),
        "events_by_kind": agg("events_by_kind"),
        "opportunity_recorder": agg("opportunity_recorder"),
        "scheduler_latency": sched_lat,
    },
    "caveats": [
        "Phase 21 completed-quote counts here are latest-per-route evaluations from run reports plus event-log completed events; Phase 20's 44 is event-log completed quotes. Compare like-for-like via completed_events_total.",
        "Windows are different market moments; distribution deltas are directional, not causal proof beyond the code-level fixes.",
    ],
}
dump("phase20_vs_phase21.json", comparison)
print("extraction done")
