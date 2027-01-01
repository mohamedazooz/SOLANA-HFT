#!/usr/bin/env python3
"""Extract Phase 18 forensic artifacts and verify secret hygiene."""
import json
import re
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ART = Path(__file__).resolve().parent
RUNS = ["runA-curated", "runB-targeted", "runC-targeted"]


def pct(vals, p):
    if not vals:
        return None
    s = sorted(vals)
    idx = (len(s) - 1) * p // 100
    return s[idx]


def main():
    meta = json.loads((ART / "shadow-run-metadata.json").read_text(encoding="utf-8"))
    meta_by_run = {m["run"]: m for m in meta}

    funnel = {}
    rejections = {}
    latencies = {}
    quality = {}
    missed = {}
    replay_cmp = {}
    run_summary = {}
    merged_events = []

    secret_hits = []
    secret_re = re.compile(
        r"(api[-_]?key\s*=\s*(?!<redacted>)[A-Za-z0-9_\-]{8,}|sk_[A-Za-z0-9_\-]{8,}|PRIVATE_KEY\s*=\s*\S+)",
        re.I,
    )

    for run in RUNS:
        rp = ART / f"{run}-report.json"
        data = json.loads(rp.read_text(encoding="utf-8"))
        ha = data.get("harvest_accounting", {}) or {}
        p8 = data.get("phase8_immutable_snapshot_metrics", {}) or {}
        pf = data.get("priority_fee_telemetry", {}) or {}
        rec = data.get("targeted_account_recovery", {}) or {}
        neg = data.get("negative_account_cache", {}) or {}
        sched = data.get("quote_scheduler", {}) or {}
        opp_rec = data.get("opportunity_recorder", {}) or {}
        opp_rep = data.get("opportunity_replay", {}) or {}
        probe = data.get("fee_diagnostic_probe", {}) or {}
        rf = data.get("route_funnel_by_hop_count", {}) or {}

        # Read recorded JSONL events
        ev_path = ART / f"{run}-opportunity_events.jsonl"
        events = []
        if ev_path.exists():
            for line in ev_path.read_text(encoding="utf-8").splitlines():
                if line.strip():
                    ev = json.loads(line)
                    ev["run"] = run
                    events.append(ev)
                    merged_events.append(ev)

        ev_lat = [e["stage_latency_us"] for e in events if isinstance(e.get("stage_latency_us"), int)]
        ev_gross = [e["gross_profit_raw"] for e in events if isinstance(e.get("gross_profit_raw"), int)]
        ev_net = [e["net_profit_raw"] for e in events if isinstance(e.get("net_profit_raw"), int)]
        ev_rej = Counter(e["rejection_reason"] for e in events if e.get("rejection_reason"))
        ev_hop = Counter(str(e.get("hop_count", 0)) for e in events)
        fee_complete_count = sum(
            1 for e in events if isinstance(e.get("fee_breakdown"), dict) and e["fee_breakdown"].get("costs_complete")
        )
        fee_incomplete_count = sum(
            1 for e in events if isinstance(e.get("fee_breakdown"), dict) and not e["fee_breakdown"].get("costs_complete")
        )

        # Find best gross across route_evaluations if present
        route_evals = data.get("route_evaluations", []) or []
        best_gross = max(ev_gross) if ev_gross else None
        for re_ev in route_evals:
            g = re_ev.get("gross_profit_raw")
            if g is not None:
                try:
                    gi = int(g)
                    if best_gross is None or gi > best_gross:
                        best_gross = gi
                except Exception:
                    pass

        gross_pos = sum(1 for g in ev_gross if g > 0)
        net_pos = sum(1 for n in ev_net if n > 0)

        funnel[run] = {
            "monitored_pools": data.get("monitored_pool_count"),
            "candidates_discovered": data.get("candidate_route_count"),
            "discovered_by_hop": rf,
            "harvested": ha.get("harvested"),
            "accepted": ha.get("accepted"),
            "stale_discarded": ha.get("stale_discarded"),
            "exact_quotes_completed": ha.get("exact_quote_completed"),
            "snapshot_rejected": ha.get("snapshot_rejected"),
            "guard_captured": (p8.get("funnel") or {}).get("candidates_snapshot_captured"),
            "guard_certified": (p8.get("funnel") or {}).get("candidates_snapshot_certified"),
            "guard_eq_started": (p8.get("funnel") or {}).get("candidates_exact_quote_started"),
            "guard_eq_completed": (p8.get("funnel") or {}).get("candidates_exact_quote_completed"),
            "two_hop_certified": (p8.get("quote") or {}).get("two_hop_quote_count"),
            "three_hop_certified": (p8.get("quote") or {}).get("three_hop_quote_count"),
            "scheduler_enqueued_by_hop": sched.get("scheduler_enqueued_by_hop_count"),
            "scheduler_consumed_by_hop": sched.get("scheduler_consumed_by_hop_count"),
            "scheduler_borrowed_by_hop": sched.get("scheduler_borrowed_capacity_by_hop_count"),
            "fee_complete_events": fee_complete_count,
            "fee_incomplete_events": fee_incomplete_count,
            "gross_positive": gross_pos,
            "net_positive": net_pos,
            "qualified": opp_rep.get("qualified_count", 0),
        }

        rejections[run] = {
            "stale_discard_reasons": ha.get("stale_discard_reasons"),
            "fee_incomplete_reasons": ha.get("fee_incomplete_reasons"),
            "recorded_event_rejections": dict(ev_rej.most_common()),
            "final_unique_route_status_counts": data.get("final_unique_route_status_counts"),
            "recovery_by_reason": rec.get("by_reason"),
        }

        latencies[run] = {
            "capture_p50_us": ((p8.get("snapshot") or {}).get("snapshot_capture_latency_us") or {}).get("p50"),
            "capture_p95_us": ((p8.get("snapshot") or {}).get("snapshot_capture_latency_us") or {}).get("p95"),
            "cert_p50_us": ((p8.get("snapshot") or {}).get("snapshot_certification_latency_us") or {}).get("p50"),
            "eq_p50_us": ((p8.get("quote") or {}).get("exact_quote_latency_us") or {}).get("p50"),
            "eq_p95_us": ((p8.get("quote") or {}).get("exact_quote_latency_us") or {}).get("p95"),
            "scheduler_wait_p50_us": sched.get("scheduler_wait_p50_us"),
            "scheduler_wait_p95_us": sched.get("scheduler_wait_p95_us"),
            "execution_p50_us": sched.get("execution_p50_us"),
            "execution_p95_us": sched.get("execution_p95_us"),
            "recorded_stage_p50_us": pct(ev_lat, 50),
            "recorded_stage_p90_us": pct(ev_lat, 90),
            "recorded_stage_p95_us": pct(ev_lat, 95),
            "recorded_stage_p99_us": pct(ev_lat, 99),
            "recorded_stage_max_us": max(ev_lat) if ev_lat else None,
            "fee_prewarm_queue_wait_p50_ms": pf.get("fee_prewarm_queue_wait_p50_ms"),
            "fee_prewarm_provider_latency_p50_ms": pf.get("fee_prewarm_provider_latency_p50_ms"),
        }

        quality[run] = {
            "best_gross_raw": best_gross,
            "gross_profit_count": len(ev_gross),
            "gross_positive_count": gross_pos,
            "net_positive_count": net_pos,
            "gross_p50_raw": pct(ev_gross, 50),
            "gross_p95_raw": pct(ev_gross, 95),
            "fee_complete_events": fee_complete_count,
            "fee_incomplete_events": fee_incomplete_count,
            "events_by_hop": dict(ev_hop),
            "profitability_verdict": "NO PROFITABLE OPPORTUNITY PROVEN" if net_pos == 0 else "CANDIDATE_FOUND",
        }

        missed[run] = {
            "classifications": opp_rep.get("classifications", {}),
            "unverifiable_never_counted_as_profit": True,
        }

        replay_cmp[run] = {
            "recorder_summary": opp_rec,
            "replay_report": opp_rep,
        }

        run_summary[run] = {
            "elapsed_s": meta_by_run.get(run, {}).get("elapsed_s"),
            "exit_code": meta_by_run.get(run, {}).get("exit_code"),
            "accounting_invariant": ha.get("accounting_invariant_holds"),
            "lifecycle_invariant": (data.get("candidate_lifecycle") or {}).get("invariant_holds", (data.get("candidate_lifecycle") or {}).get("invariant_ok")),
            "priority_fee_telemetry": pf,
            "sync_live_observed": probe.get("sync_live_observed"),
            "sync_attempts": probe.get("sync_attempts"),
            "targeted_account_recovery": rec,
            "negative_account_cache": neg,
            "opportunity_recorder": opp_rec,
            "best_gross_raw": best_gross,
            "gross_positive": gross_pos,
            "net_positive": net_pos,
            "max_slot_skew_env": meta_by_run.get(run, {}).get("process_config", {}).get("MAX_SLOT_SKEW"),
            "scan_simulate_env": meta_by_run.get(run, {}).get("process_config", {}).get("SCAN_SIMULATE"),
        }

    # Check stdout/stderr logs for slot stall warnings & unclassified errors
    log_checks = {}
    for run in RUNS:
        stderr_txt = (ART / f"{run}.stderr.log").read_text(encoding="utf-8", errors="ignore")
        stdout_txt = (ART / f"{run}.stdout.log").read_text(encoding="utf-8", errors="ignore")
        combined = stderr_txt + "\n" + stdout_txt
        log_checks[run] = {
            "slot_stall_warnings": combined.count("WebSocket slot stall detected"),
            "unclassified_errors": combined.count("code=unclassified"),
        }
    run_summary["log_checks"] = log_checks

    # Parse workspace-test.log total passed/failed/ignored (PowerShell Tee-Object may write UTF-16LE)
    wt_path = ART / "workspace-test.log"
    if wt_path.exists():
        raw = wt_path.read_bytes()
        wt_txt = raw.decode("utf-16-le", errors="ignore") if raw.startswith(b"\xff\xfe") or b"\x00" in raw[:200] else raw.decode("utf-8", errors="ignore")
        passed = sum(int(m) for m in re.findall(r"test result: ok\. (\d+) passed;", wt_txt))
        failed = sum(int(m) for m in re.findall(r"(\d+) failed;", wt_txt))
        ignored = sum(int(m) for m in re.findall(r"(\d+) ignored;", wt_txt))
        run_summary["workspace_tests"] = {"passed": passed, "failed": failed, "ignored": ignored}

    # Write required artifacts
    (ART / "opportunity_events.jsonl").write_text(
        "\n".join(json.dumps(e) for e in merged_events) + ("\n" if merged_events else ""),
        encoding="utf-8",
    )
    (ART / "opportunity_funnel.json").write_text(json.dumps(funnel, indent=2), encoding="utf-8")
    (ART / "rejection_analysis.json").write_text(json.dumps(rejections, indent=2), encoding="utf-8")
    (ART / "latency_breakdown.json").write_text(json.dumps(latencies, indent=2), encoding="utf-8")
    (ART / "opportunity_quality.json").write_text(json.dumps(quality, indent=2), encoding="utf-8")
    (ART / "missed_opportunities.json").write_text(json.dumps(missed, indent=2), encoding="utf-8")
    (ART / "replay_comparison.json").write_text(json.dumps(replay_cmp, indent=2), encoding="utf-8")
    (ART / "run_summary.json").write_text(json.dumps(run_summary, indent=2), encoding="utf-8")

    # Secret scan
    for p in ART.iterdir():
        if p.is_file() and p.suffix in (".json", ".jsonl", ".log"):
            txt = p.read_text(encoding="utf-8", errors="ignore")
            for m in secret_re.finditer(txt):
                secret_hits.append((p.name, m.group(0)[:32]))
    print("MERGED_EVENTS:", len(merged_events))
    print("SECRET_SCAN_HITS:", secret_hits)
    print(json.dumps(run_summary.get("workspace_tests"), indent=2))
    print("LOG_CHECKS:", json.dumps(log_checks))


if __name__ == "__main__":
    main()
