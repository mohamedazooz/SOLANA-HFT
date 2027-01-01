#!/usr/bin/env python3
"""Extract Phase 19 machine-readable artifacts and print Phase 18 vs Phase 19 summary."""
import json
import re
from collections import Counter
from pathlib import Path

ART = Path(__file__).resolve().parent
P18 = ART.parent / "phase18-opportunity-quality-capture-recording-20261231"
RUNS = ["runA-curated", "runB-targeted", "runC-targeted"]


def pct(vals, p):
    if not vals:
        return None
    s = sorted(vals)
    idx = (len(s) - 1) * p // 100
    return s[idx]


def parse_int(v):
    if isinstance(v, int) and not isinstance(v, bool):
        return v
    if isinstance(v, str):
        try:
            return int(v)
        except ValueError:
            return None
    return None


def main():
    merged_events = []
    run_summary = {}
    funnel = {}
    latency = {}
    rejections = {}
    quality = {}
    missed = {}
    replay_cmp = {}
    fee_cmp = {}

    for run in RUNS:
        rp = ART / f"{run}-report.json"
        ep = ART / f"{run}-opportunity_events.jsonl"
        d = json.loads(rp.read_text(encoding="utf-8"))
        events = []
        if ep.exists():
            for line in ep.read_text(encoding="utf-8").splitlines():
                if line.strip():
                    ev = json.loads(line)
                    events.append(ev)
                    merged_events.append({**ev, "run": run})

        ha = d.get("harvest_accounting", {})
        p8 = d.get("phase8_immutable_snapshot_metrics", {})
        qs = d.get("quote_scheduler", {})
        pf = d.get("priority_fee_telemetry", {})
        rec = d.get("opportunity_recorder", {})
        rep = d.get("opportunity_replay", {})
        rf = d.get("route_funnel_by_hop_count", {})
        neg = d.get("negative_account_cache", {})
        tar = d.get("targeted_account_recovery", {})
        probe = d.get("fee_diagnostic_probe", {})

        eq_events = [e for e in events if e.get("kind") == "exact_quote_completed"]
        fee_complete_eq = sum(
            1 for e in eq_events if (e.get("fee_breakdown") or {}).get("costs_complete") is True
        )
        fee_incomplete_eq = len(eq_events) - fee_complete_eq
        gross_vals = [parse_int(e.get("gross_profit_raw")) for e in eq_events]
        gross_vals = [g for g in gross_vals if g is not None]
        gross_pos = sum(1 for g in gross_vals if g > 0)
        net_vals = [parse_int(e.get("net_profit_raw")) for e in eq_events]
        net_vals = [n for n in net_vals if n is not None]
        net_pos = sum(1 for n in net_vals if n > 0)

        funnel[run] = {
            "monitored_pools": d.get("monitored_pool_count"),
            "candidates_discovered": d.get("candidate_route_count"),
            "discovered_by_hop": rf,
            "harvested": ha.get("harvested_total"),
            "accepted": ha.get("harvested_accepted"),
            "stale_discarded": ha.get("harvested_stale"),
            "exact_quotes_completed": len(eq_events),
            "guard_captured": p8.get("captured_snapshots"),
            "guard_certified": p8.get("certified_snapshots"),
            "guard_eq_started": p8.get("exact_quote_started"),
            "guard_eq_completed": p8.get("exact_quote_completed"),
            "two_hop_certified": p8.get("two_hop_certified_quotes"),
            "three_hop_certified": p8.get("three_hop_certified_quotes"),
            "scheduler_enqueued_by_hop": qs.get("scheduler_enqueued_by_hop_count"),
            "scheduler_consumed_by_hop": qs.get("scheduler_consumed_by_hop_count"),
            "scheduler_borrowed_by_hop": qs.get("scheduler_borrowed_capacity_by_hop_count"),
            "fee_complete_exact_quotes": fee_complete_eq,
            "fee_incomplete_exact_quotes": fee_incomplete_eq,
            "gross_positive": gross_pos,
            "net_positive": net_pos,
            "qualified": rep.get("qualified_count", 0),
        }

        latency[run] = {
            "capture_p50_us": p8.get("capture_p50_us"),
            "capture_p95_us": p8.get("capture_p95_us"),
            "cert_p50_us": p8.get("cert_p50_us"),
            "eq_p50_us": p8.get("eq_p50_us"),
            "eq_p95_us": p8.get("eq_p95_us"),
            "scheduler_wait_p50_us": qs.get("scheduler_wait_p50_us"),
            "scheduler_wait_p95_us": qs.get("scheduler_wait_p95_us"),
            "scheduler_wait_p99_us": qs.get("scheduler_wait_p99_us"),
            "scheduler_wait_by_hop_us": qs.get("scheduler_wait_by_hop_us"),
            "scheduler_wait_by_tier_us": qs.get("scheduler_wait_by_tier_us"),
            "evicted_expired_total": qs.get("evicted_expired_total"),
            "expired_total": qs.get("expired_total"),
            "penalized_routes_count": qs.get("penalized_routes_count"),
            "execution_p50_us": qs.get("execution_p50_us"),
            "execution_p95_us": qs.get("execution_p95_us"),
            "execution_p99_us": qs.get("execution_p99_us"),
        }

        rejections[run] = {
            "stale_discard_reasons": ha.get("stale_discard_reasons", {}),
            "fee_incomplete_reasons": ha.get("fee_incomplete_reasons", {}),
            "replay_rejection_counts": rep.get("rejection_counts", {}),
            "recovery_by_reason": tar.get("by_reason", {}),
            "final_unique_route_status_counts": d.get("final_unique_route_status_counts", {}),
        }

        quality[run] = {
            "best_gross_raw": max(gross_vals) if gross_vals else None,
            "gross_profit_count": len(gross_vals),
            "gross_positive_count": gross_pos,
            "net_positive_count": net_pos,
            "gross_p50_raw": pct(gross_vals, 50),
            "gross_p95_raw": pct(gross_vals, 95),
            "fee_complete_exact_quotes": fee_complete_eq,
            "fee_incomplete_exact_quotes": fee_incomplete_eq,
            "fee_complete_pct": round(100.0 * fee_complete_eq / len(eq_events), 2) if eq_events else 0.0,
            "profitability_verdict": (
                "PROFITABLE OPPORTUNITY FOUND" if net_pos > 0 else "NO PROFITABLE OPPORTUNITY PROVEN"
            ),
        }

        missed[run] = {
            "classifications": rep.get("classifications", {}),
            "missed_opportunity_reasons": rep.get("missed_opportunity_reasons", {}),
            "unverifiable_never_counted_as_profit": True,
        }

        replay_cmp[run] = {
            "recorder_summary": rec,
            "replay_report": rep,
        }

        fee_cmp[run] = {
            "fee_oracle_cache_hits": pf.get("fee_oracle_cache_hits"),
            "fee_oracle_cache_misses": pf.get("fee_oracle_cache_misses"),
            "fee_oracle_cache_expired": pf.get("fee_oracle_cache_expired"),
            "fee_cache_fresh_at_exact_quote": pf.get("fee_cache_fresh_at_exact_quote"),
            "fee_cache_expired_at_exact_quote": pf.get("fee_cache_expired_at_exact_quote"),
            "fee_cache_miss_at_exact_quote": pf.get("fee_cache_miss_at_exact_quote"),
            "fee_active_key_registrations": pf.get("fee_active_key_registrations"),
            "fee_active_registered_key_sets": pf.get("fee_active_registered_key_sets"),
            "fee_prewarm_completed": pf.get("fee_prewarm_completed"),
            "fee_prewarm_failed": pf.get("fee_prewarm_failed"),
            "fee_prewarm_cache_updated": pf.get("fee_prewarm_cache_updated"),
            "fee_refresh_cooldown_skipped": pf.get("fee_refresh_cooldown_skipped"),
            "fee_refresh_backoff_skipped": pf.get("fee_refresh_backoff_skipped"),
            "provider_cooldown_skips": pf.get("provider_cooldown_skips"),
            "sync_attempts": pf.get("sync_attempts"),
            "sync_live_observed": pf.get("sync_live_observed"),
            "probe_complete": probe.get("complete_count"),
            "probe_total": probe.get("probe_count"),
        }

        run_summary[run] = {
            "accounting_invariant": ha.get("invariant_ok"),
            "negative_account_cache": neg,
            "fee": fee_cmp[run],
            "funnel": funnel[run],
            "latency": latency[run],
            "quality": quality[run],
            "events_written": rec.get("written"),
            "events_dropped": rec.get("dropped_total"),
            "degraded": rec.get("degraded"),
            "events_by_kind": rep.get("events_by_kind", {}),
        }

    (ART / "opportunity_events.jsonl").write_text(
        "\n".join(json.dumps(e) for e in merged_events) + ("\n" if merged_events else ""),
        encoding="utf-8",
    )
    (ART / "opportunity_funnel.json").write_text(json.dumps(funnel, indent=2), encoding="utf-8")
    (ART / "latency_breakdown.json").write_text(json.dumps(latency, indent=2), encoding="utf-8")
    (ART / "rejection_analysis.json").write_text(json.dumps(rejections, indent=2), encoding="utf-8")
    (ART / "opportunity_quality.json").write_text(json.dumps(quality, indent=2), encoding="utf-8")
    (ART / "missed_opportunities.json").write_text(json.dumps(missed, indent=2), encoding="utf-8")
    (ART / "replay_comparison.json").write_text(json.dumps(replay_cmp, indent=2), encoding="utf-8")
    (ART / "run_summary.json").write_text(json.dumps(run_summary, indent=2), encoding="utf-8")

    # Secret scan across all files in ART
    secret_patterns = [
        r"api[-_]?key=[A-Za-z0-9]{16,}",
        r"sk_[A-Za-z0-9_\-]{16,}",
        r"helius-rpc\.com/\?api-key=",
    ]
    hits = []
    for p in ART.iterdir():
        if p.is_file() and p.name != "extract_phase19.py":
            txt = p.read_text(encoding="utf-8", errors="ignore")
            for pat in secret_patterns:
                if re.search(pat, txt, re.I):
                    hits.append(f"{p.name}:{pat}")
    print("SECRET_SCAN_HITS:", hits)
    print("\n=== PHASE 19 HEADLINE METRICS ===")
    for run in RUNS:
        f = funnel[run]
        la = latency[run]
        fc = fee_cmp[run]
        q = quality[run]
        rs = run_summary[run]
        print(
            f"{run}: harvested={f['harvested']} accepted={f['accepted']} stale={f['stale_discarded']} "
            f"eq={f['exact_quotes_completed']} fee_ok={f['fee_complete_exact_quotes']}/{f['exact_quotes_completed']} ({q['fee_complete_pct']}%) "
            f"3h_cert={f['three_hop_certified']} gross_best={q['best_gross_raw']} "
            f"sched_p50={la['scheduler_wait_p50_us']}us sched_p95={la['scheduler_wait_p95_us']}us "
            f"evicted_exp={la['evicted_expired_total']} "
            f"fee_hits={fc['fee_oracle_cache_hits']} misses={fc['fee_oracle_cache_misses']} exp={fc['fee_oracle_cache_expired']} "
            f"reg_keys={fc['fee_active_registered_key_sets']} "
            f"events={rs['events_written']} drop={rs['events_dropped']} deg={rs['degraded']}"
        )
    print("\nEVENTS_BY_KIND:")
    for run in RUNS:
        print(f"  {run}: {run_summary[run]['events_by_kind']}")


if __name__ == "__main__":
    main()
