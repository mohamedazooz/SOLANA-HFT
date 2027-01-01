#!/usr/bin/env python3
import json
from pathlib import Path
ART = Path(__file__).resolve().parent
def load(p):
    try: return json.loads(Path(p).read_text(encoding="utf-8"))
    except Exception as e: return {"_err": str(e)}
def pick(d, *keys):
    out = {}
    cur = d
    for k in keys:
        if not isinstance(cur, dict) or k not in cur: return None
        cur = cur[k]
    return cur
runs = {}
for name, path in [("runA","runA-curated-report.json"),("runB","runB-targeted-report.json"),("runC","runC-targeted-report.json")]:
    d = load(ART/path)
    runs[name] = {
        "harvest": d.get("harvest_accounting"),
        "rpc_efficiency": d.get("rpc_efficiency"),
        "stage0": d.get("stage0_mint_hygiene"),
        "worker_utilization": d.get("worker_utilization"),
        "stage_latency": d.get("stage_latency"),
        "rpc_singleflight_and_concurrency": d.get("rpc_singleflight_and_concurrency"),
        "quote_scheduler": d.get("quote_scheduler"),
        "fee_diagnostic_probe_summary": {k:v for k,v in (d.get("fee_diagnostic_probe") or {}).items() if k!="results"},
        "fee_probe_results": [(r.get("priority_fee_status"), r.get("priority_fee_source"), r.get("costs_complete")) for r in (d.get("fee_diagnostic_probe") or {}).get("results",[])],
        "priority_fee_telemetry": d.get("priority_fee_telemetry"),
        "monitored_pool_count": d.get("monitored_pool_count"),
        "candidate_route_count": d.get("candidate_route_count"),
        "fully_costed_candidate_count": d.get("fully_costed_candidate_count"),
        "positive_candidate_count": d.get("positive_candidate_count"),
        "rejection_reason_counts": d.get("final_unique_route_rejection_reason_counts"),
    }
(ART/"comparison-extract.json").write_text(json.dumps(runs,indent=2),encoding="utf-8")
for name,r in runs.items():
    h=r["harvest"] or {}
    sl=r["stage_latency"] or {}
    def lat(stage):
        s=sl.get(stage) or {}
        return (s.get("p50_us"),s.get("p95_us"),s.get("p99_us"),s.get("count"))
    print(name, "harvested",h.get("harvested"),"stale",h.get("stale_discarded"),"exact",h.get("exact_quote_completed"),"invariant",h.get("accounting_invariant_holds"))
    print("  batch_fetch_rpc p50/p95/p99_us",lat("account_batch_fetch_rpc"),"clock",lat("clock_fetch_rpc"),"quote_exec_cpu",lat("quote_execution_cpu"))
    print("  probe",r["fee_probe_results"])
    print("  telemetry",r["priority_fee_telemetry"])
    kc=((r["rpc_singleflight_and_concurrency"] or {}).get("key_coalescing") or {})
    print("  coalescing hits",kc.get("coalescing_hit_count"),"batch_req",kc.get("batch_requests"),"slot_mismatch",kc.get("context_slot_mismatch_count"),"skew_max",kc.get("slot_skew_max"),"refetch",kc.get("coherent_refetch_count"))
    print("  per_provider", {k:(v.get("requests_issued"),v.get("health")) for k,v in (((r["rpc_singleflight_and_concurrency"] or {}).get("per_provider") or {}).items())})
print("wrote comparison-extract.json")
