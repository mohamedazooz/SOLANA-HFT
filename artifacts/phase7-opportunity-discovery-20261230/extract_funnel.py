#!/usr/bin/env python3
"""Phase 7 root-cause extraction from prior run reports (read-only).
Dumps per-stage funnel counts + gross-profit distribution of exact evaluations."""
import json
from pathlib import Path
ROOT = Path(__file__).resolve().parents[2]
OUT = Path(__file__).with_name("funnel-extract.json")

def load(p):
    try: return json.loads(Path(p).read_text(encoding="utf-8"))
    except Exception as e: return {"_err": str(e)}

def find_keys(d, needle, prefix="", hits=None):
    if hits is None: hits = {}
    if isinstance(d, dict):
        for k, v in d.items():
            path = f"{prefix}.{k}" if prefix else k
            if needle in k.lower() and isinstance(v, (int, float, str, bool)):
                hits[path] = v
            find_keys(v, needle, path, hits)
    elif isinstance(d, list):
        for i, v in enumerate(d[:3]):
            find_keys(v, needle, f"{prefix}[{i}]", hits)
    return hits

def analyze(label, path):
    d = load(path)
    evs = d.get("exact_evaluations") or d.get("exact_quote_evaluations") or []
    gross = []
    for e in evs:
        g = e.get("gross_profit_in_loan_mint_raw") or e.get("gross_profit_raw")
        try: gross.append(int(g))
        except Exception: pass
    gross_sorted = sorted(gross, reverse=True)
    spot = find_keys(d, "spot")
    return {
        "label": label,
        "top_scalar_keys": {k: d[k] for k in d if isinstance(d.get(k), (int, float, str, bool))},
        "discovery_funnel": d.get("discovery_funnel"),
        "discovery_funnel_pools": d.get("discovery_funnel_pools"),
        "final_route_status_counts": d.get("final_unique_route_status_counts"),
        "final_rejection_reason_counts": d.get("final_unique_route_rejection_reason_counts"),
        "harvest_accounting": d.get("harvest_accounting"),
        "exact_evaluations_count": len(evs),
        "gross_values_desc_top10": gross_sorted[:10],
        "gross_positive_count": sum(1 for g in gross if g > 0),
        "spot_related_scalars": spot,
        "curated_market_funnel": d.get("curated_market_funnel"),
        "quote_scheduler_summary": {k: v for k, v in (d.get("quote_scheduler") or {}).items() if k != "per_family" and k != "per_market"},
        "per_market": (d.get("quote_scheduler") or {}).get("per_market"),
        "candidate_route_count": d.get("candidate_route_count"),
        "monitored_pool_count": d.get("monitored_pool_count"),
        "exact_evaluated_route_count": d.get("exact_evaluated_route_count"),
        "fee_diagnostic_probe": {k: v for k, v in (d.get("fee_diagnostic_probe") or {}).items() if k != "results"},
    }

runs = [
    ("P6-runA", ROOT/"artifacts/phase6-20261230/runA-curated-report.json"),
    ("P6-runB", ROOT/"artifacts/phase6-20261230/runB-targeted-report.json"),
    ("AI-runA", ROOT/"artifacts/account-integrity-20261230/runA-curated-report.json"),
    ("AI-runB", ROOT/"artifacts/account-integrity-20261230/runB-targeted-report.json"),
    ("AI-runC", ROOT/"artifacts/account-integrity-20261230/runC-targeted-report.json"),
]
out = {label: analyze(label, p) for label, p in runs}
OUT.write_text(json.dumps(out, indent=2), encoding="utf-8")
for label, r in out.items():
    print("==", label, "candidates", r["candidate_route_count"], "exact_evaluated_routes", r["exact_evaluated_route_count"], "monitored", r["monitored_pool_count"])
    print(" status_counts", r["final_route_status_counts"])
    print(" rejection_reasons", r["final_rejection_reason_counts"])
    print(" harvest", {k: (r["harvest_accounting"] or {}).get(k) for k in ("harvested","stale_discarded","accepted","snapshot_rejected","exact_quote_completed","gross_positive","queue_expired")})
    print(" gross_top10", r["gross_values_desc_top10"], "gross_pos", r["gross_positive_count"], "n_evals", r["exact_evaluations_count"])
    print(" spot_scalars", r["spot_related_scalars"])
    print(" discovery_funnel", str(r["discovery_funnel"])[:400])
    print(" scheduler", str(r["quote_scheduler_summary"])[:400])
print("wrote", OUT)
