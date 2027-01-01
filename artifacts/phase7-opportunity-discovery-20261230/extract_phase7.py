#!/usr/bin/env python3
import json, re
from pathlib import Path
ART = Path(__file__).resolve().parent
def load(p):
    try: return json.loads(Path(p).read_text(encoding="utf-8"))
    except Exception as e: return {"_err": str(e)}
out = {}
for name in ["runA-curated", "runB-targeted", "runC-targeted"]:
    d = load(ART / f"{name}-report.json")
    evs = d.get("exact_evaluations") or d.get("exact_quote_evaluations") or []
    gross = []
    for e in evs:
        g = e.get("gross_profit_in_loan_mint_raw") or e.get("gross_profit_raw")
        try: gross.append(int(g))
        except Exception: pass
    # candidate hop-length distribution
    hops = {}
    cands = d.get("candidate_routes") or d.get("candidates") or []
    for c in cands:
        rh = c.get("route_hops") or []
        hops[str(len(rh))] = hops.get(str(len(rh)), 0) + 1
    # spot screener stderr line
    err = (ART / f"{name}.stderr.log").read_text(encoding="utf-8", errors="ignore")
    m = re.search(r"Spot pre-screener: ([^\n]+)", err)
    # stdout route_reevaluated events: collect gross values
    stdout_events = []
    for line in (ART / f"{name}.stdout.log").read_text(encoding="utf-8", errors="ignore").splitlines():
        line = line.strip()
        if not line.startswith("{"): continue
        try: obj = json.loads(line)
        except Exception: continue
        if obj.get("event") in ("route_reevaluated", "route_evaluated") or "gross_profit" in json.dumps(obj)[:2000]:
            stdout_events.append(obj)
    def gval(o):
        for k in ("gross_profit_in_loan_mint_raw", "gross_profit_raw", "gross_profit_lamports"):
            v = o.get(k)
            try:
                if v is not None: return int(v)
            except Exception: pass
        return None
    stdout_gross = sorted([g for g in (gval(o) for o in stdout_events) if g is not None], reverse=True)
    bg_live = err.count("status=live_observed")
    out[name] = {
        "harvest": d.get("harvest_accounting"),
        "candidates": d.get("candidate_route_count"),
        "exact_evaluated_routes": d.get("exact_evaluated_route_count"),
        "monitored": d.get("monitored_pool_count"),
        "hops_distribution": hops,
        "spot_screener_line": m.group(1) if m else None,
        "report_gross_top10": sorted(gross, reverse=True)[:10],
        "report_gross_positive": sum(1 for g in gross if g > 0),
        "stdout_events": len(stdout_events),
        "stdout_gross_top10": stdout_gross[:10],
        "stdout_gross_positive": sum(1 for g in stdout_gross if g > 0),
        "fee_probe": {k: v for k, v in (d.get("fee_diagnostic_probe") or {}).items() if k != "results"},
        "fee_probe_results": [(r.get("priority_fee_status"), r.get("costs_complete")) for r in (d.get("fee_diagnostic_probe") or {}).get("results", [])],
        "fee_telemetry": d.get("priority_fee_telemetry"),
        "bg_live_refreshes": bg_live,
        "final_status_counts": d.get("final_unique_route_status_counts"),
        "rejection_reason_counts": d.get("final_unique_route_rejection_reason_counts"),
        "fully_costed": d.get("fully_costed_candidate_count"),
        "positive": d.get("positive_candidate_count"),
        "stage_latency_batch": (d.get("stage_latency") or {}).get("account_batch_fetch_rpc"),
        "stage_latency_quote_cpu": (d.get("stage_latency") or {}).get("quote_execution_cpu"),
        "top_candidates_from_report": sorted(
            [{"gross": int(e["gross_profit_in_loan_mint_raw"])} for e in evs if str(e.get("gross_profit_in_loan_mint_raw", "")).lstrip("-").isdigit()],
            key=lambda x: x["gross"], reverse=True)[:20],
    }
    print("==", name, "cands", out[name]["candidates"], "hops", hops, "exact_routes", out[name]["exact_evaluated_routes"])
    print(" harvest", {k: (out[name]["harvest"] or {}).get(k) for k in ("harvested","stale_discarded","accepted","snapshot_rejected","exact_quote_completed","gross_positive","net_positive","fee_incomplete")})
    print(" spot", out[name]["spot_screener_line"])
    print(" report_gross_top", out[name]["report_gross_top10"], "pos", out[name]["report_gross_positive"])
    print(" stdout_gross_top", out[name]["stdout_gross_top10"], "pos", out[name]["stdout_gross_positive"], "events", out[name]["stdout_events"])
    print(" probe", out[name]["fee_probe_results"], "telemetry_sync", {k: (out[name]["fee_telemetry"] or {}).get(k) for k in ("sync_attempts","sync_live_observed","sync_concurrency_saturated","background_spawned")})
    print(" status", out[name]["final_status_counts"])
(ART / "phase7-extract.json").write_text(json.dumps(out, indent=2), encoding="utf-8")
print("wrote phase7-extract.json")
