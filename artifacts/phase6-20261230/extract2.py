#!/usr/bin/env python3
import json, re
from pathlib import Path
ART = Path(__file__).resolve().parent
d = json.loads((ART/"comparison-extract.json").read_text(encoding="utf-8"))
for name, r in d.items():
    print("==", name)
    print(" rpc_efficiency", r["rpc_efficiency"])
    print(" stage0", r["stage0"])
    print(" worker_util", r["worker_utilization"], "monitored", r["monitored_pool_count"], "routes", r["candidate_route_count"], "fully_costed", r["fully_costed_candidate_count"], "positive", r["positive_candidate_count"])
    qs = r["quote_scheduler"] or {}
    for k in ("queue_wait_us","worker_execution_us","execution_us","per_family"):
        if k in qs: print(" scheduler", k, str(qs[k])[:300])
    sl = r["stage_latency"] or {}
    for stage in ("provider_selection_cpu","snapshot_assembly_cpu","snapshot_validation_cpu","account_batch_fetch_rpc","provider_attempt_total_rpc","clock_fetch_rpc","quote_execution_cpu"):
        if stage in sl: print(" stage", stage, sl[stage])
    kc = ((r["rpc_singleflight_and_concurrency"] or {}).get("key_coalescing") or {})
    print(" coalescer", {k: kc.get(k) for k in ("account_level_requests","unique_account_keys_requested","coalescing_hit_count","partial_overlap_count","batch_requests","missing_account_count","revision_mismatch_count","context_slot_mismatch_count","cancelled_consumers","slot_skew_max","slot_skew_avg_x100","coherent_refetch_count","coherent_refetch_keys","clock_temporal_cache_enabled")})
    print(" clock_temporal", (r["rpc_singleflight_and_concurrency"] or {}).get("clock_temporal_cache_enabled"))
    print(" harvest", {k:(r["harvest"] or {}).get(k) for k in ("harvested","stale_discarded","accepted","snapshot_rejected","exact_quote_completed","gross_positive","gross_unprofitable","net_positive","net_unprofitable","fee_incomplete","queue_expired","cancelled","worker_started","worker_completed")})
    print(" terminal", (r["harvest"] or {}).get("terminal_reasons"))
for run in ["runA-curated","runB-targeted","runC-targeted","runD-diag-sync1500"]:
    t = (ART/f"{run}.stderr.log").read_text(encoding="utf-8",errors="ignore")
    print(run, "bg_completed", t.count("priority fee refresh completed"), "bg_live", t.count("status=live_observed"))
# benchmark summary
b = json.loads((ART/"provider-benchmark.json").read_text(encoding="utf-8"))
print("benchmark window", b["window_start_utc"], "->", b["window_end_utc"], "providers", b["provider_count"])
for r in b["results"]:
    print(" bench", r["provider_host"], r["workload"], "ok", f"{r['success']}/{r['n']}", "p50", r["p50_ms"], "p95", r["p95_ms"], "p99", r["p99_ms"], "429", r["http_429"], "403", r["http_403"], "transport", r["timeout_or_transport"])
