import json, re
from pathlib import Path

art = Path("artifacts/phase14-fee-oracle-three-hop-20261231")
out = {}
for name in ["runA-curated", "runB-targeted", "runC-targeted"]:
    d = json.loads((art / f"{name}-report.json").read_text(encoding="utf-8"))
    h = d.get("harvest_accounting", {})
    p8 = d.get("phase8_immutable_snapshot_metrics", {})
    f = p8.get("funnel", {})
    s = p8.get("snapshot", {})
    q = p8.get("quote", {})
    ft = d.get("priority_fee_telemetry", {})
    sl = d.get("stage_latency", {})
    evals = d.get("exact_quote_evaluations", [])
    hops = {}
    for e in evals:
        hc = str(e.get("route_hop_count", len(e.get("route_dexes", []))))
        hops[hc] = hops.get(hc, 0) + 1
    row = {
        "candidates": d.get("candidate_route_count"),
        "harvested": h.get("harvested"),
        "accepted": h.get("accepted"),
        "stale_discarded": h.get("stale_discarded"),
        "cancelled": h.get("cancelled"),
        "exact_quote_completed": h.get("exact_quote_completed"),
        "snapshot_rejected": h.get("snapshot_rejected"),
        "gross_positive": h.get("gross_positive"),
        "net_positive": h.get("net_positive"),
        "fee_incomplete": h.get("fee_incomplete"),
        "accounting_invariant_holds": h.get("accounting_invariant_holds"),
        "lifecycle_invariant": d.get("candidate_lifecycle", {}).get("invariant_holds"),
        "accepted_by_revision": d.get("quote_results_accepted_by_revision"),
        "accepted_by_certified_snapshot": d.get("quote_results_accepted_by_certified_snapshot"),
        "p8_captured": f.get("candidates_snapshot_captured"),
        "p8_certified": f.get("candidates_snapshot_certified"),
        "p8_eq_started": f.get("candidates_exact_quote_started"),
        "p8_eq_completed": f.get("candidates_exact_quote_completed"),
        "p8_eq_success": q.get("exact_quote_success"),
        "p8_eq_failure": q.get("exact_quote_failure"),
        "two_hop_quote_count": q.get("two_hop_quote_count"),
        "three_hop_quote_count": q.get("three_hop_quote_count"),
        "eval_hops_distribution": hops,
        "best_gross": q.get("best_gross_profit_lamports"),
        "best_net": q.get("best_net_profit_lamports"),
        "fee_telemetry": ft,
        "rev_advanced": s.get("snapshot_revision_advanced_after_capture"),
        "batch_p50_us": sl.get("account_batch_fetch_rpc", {}).get("p50_us"),
        "capture_p50_us": s.get("snapshot_capture_latency_us", {}).get("p50"),
        "cert_p50_us": s.get("snapshot_certification_latency_us", {}).get("p50"),
        "eq_p50_us": q.get("exact_quote_latency_us", {}).get("p50"),
        "terminal_reasons": h.get("terminal_reasons"),
    }
    out[name] = row
    stderr_txt = (art / f"{name}.stderr.log").read_text(encoding="utf-8", errors="ignore")
    stall_warns = len(re.findall(r"WebSocket slot stall detected", stderr_txt))
    unclass = len(re.findall(r"code=unclassified", stderr_txt))
    print(f"=== {name} ===")
    print(f"  cand={row['candidates']} harv={row['harvested']} acc={row['accepted']} stale={row['stale_discarded']} canc={row['cancelled']} eq={row['exact_quote_completed']} fee_inc={row['fee_incomplete']}")
    print(f"  HOPS: two_hop_quotes={row['two_hop_quote_count']} three_hop_quotes={row['three_hop_quote_count']} eval_hops={hops}")
    print(f"  SPAN: cap={row['p8_captured']} cert={row['p8_certified']} start={row['p8_eq_started']} comp={row['p8_eq_completed']} (ok={row['p8_eq_success']} fail={row['p8_eq_failure']})")
    print(f"  FEE ORACLE: hits={ft.get('fee_oracle_cache_hits')} misses={ft.get('fee_oracle_cache_misses')} expired={ft.get('fee_oracle_cache_expired')} bg_spawned={ft.get('background_spawned')} sync_live={ft.get('sync_live_observed')}/{ft.get('sync_attempts')}")
    print(f"  PROFIT: best_gross={row['best_gross']} gross+={row['gross_positive']} net+={row['net_positive']} inv={row['accounting_invariant_holds']}/{row['lifecycle_invariant']}")
    print(f"  LOGS: slot_stall_warns={stall_warns} unclassified={unclass}")
    print(f"  terminal={row['terminal_reasons']}")

(art / "phase14-extract.json").write_text(json.dumps(out, indent=2), encoding="utf-8")

pats = [re.compile(p, re.I) for p in [r"api[-_]?key=[A-Za-z0-9_\-]{8,}", r"sk_[A-Za-z0-9_\-]{12,}", r"Bearer\s+[A-Za-z0-9_\-\.]{16,}"]]
hits = []
for f in art.iterdir():
    if f.is_file() and f.suffix in (".log", ".json"):
        t = f.read_text(encoding="utf-8", errors="ignore")
        for p in pats:
            if p.search(t):
                hits.append((f.name, p.pattern))
print("SECRET_SCAN_HITS:", hits)
