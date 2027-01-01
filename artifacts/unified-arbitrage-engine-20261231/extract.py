import json, re
from pathlib import Path

art = Path("artifacts/unified-arbitrage-engine-20261231")
out = {}
for name in ["runA-curated", "runB-targeted", "runC-targeted"]:
    d = json.loads((art / f"{name}-report.json").read_text(encoding="utf-8"))
    h = d.get("harvest_accounting", {})
    p8 = d.get("phase8_immutable_snapshot_metrics", {})
    f = p8.get("funnel", {})
    s = p8.get("snapshot", {})
    q = p8.get("quote", {})
    r = p8.get("rejections", {})
    sl = d.get("stage_latency", {})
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
        "accounting_invariant_holds": h.get("accounting_invariant_holds"),
        "terminal_reasons": h.get("terminal_reasons"),
        "accepted_by_revision": d.get("quote_results_accepted_by_revision"),
        "accepted_by_certified_snapshot": d.get("quote_results_accepted_by_certified_snapshot"),
        "p8_captured": f.get("candidates_snapshot_captured"),
        "p8_certified": f.get("candidates_snapshot_certified"),
        "p8_eq_started": f.get("candidates_exact_quote_started"),
        "p8_eq_completed": f.get("candidates_exact_quote_completed"),
        "p8_eq_success": q.get("exact_quote_success"),
        "p8_eq_failure": q.get("exact_quote_failure"),
        "best_gross": q.get("best_gross_profit_lamports"),
        "best_net": q.get("best_net_profit_lamports"),
        "two_hop": q.get("two_hop_quote_count"),
        "three_hop": q.get("three_hop_quote_count"),
        "rev_advanced": s.get("snapshot_revision_advanced_after_capture"),
        "capture_p50_us": s.get("snapshot_capture_latency_us", {}).get("p50"),
        "capture_p95_us": s.get("snapshot_capture_latency_us", {}).get("p95"),
        "cert_p50_us": s.get("snapshot_certification_latency_us", {}).get("p50"),
        "cert_p95_us": s.get("snapshot_certification_latency_us", {}).get("p95"),
        "eq_p50_us": q.get("exact_quote_latency_us", {}).get("p50"),
        "eq_p95_us": q.get("exact_quote_latency_us", {}).get("p95"),
        "slot_skew_max": s.get("snapshot_slot_skew", {}).get("max"),
        "missing_total": s.get("snapshot_missing_accounts_total"),
        "batch_p50_us": sl.get("account_batch_fetch_rpc", {}).get("p50_us"),
        "batch_p95_us": sl.get("account_batch_fetch_rpc", {}).get("p95_us"),
        "mem_total_bytes": s.get("snapshot_memory_bytes_total"),
        "lifecycle_invariant": d.get("candidate_lifecycle", {}).get("invariant_holds"),
        "ws_health": d.get("ws_subscription_registry_summary", {}).get("feed_state_counts"),
        "ordering": d.get("account_store_ordering", {}),
        "rejections": r,
    }
    out[name] = row
    print(f"=== {name} ===")
    print(f"  cand={row['candidates']} harv={row['harvested']} acc={row['accepted']} stale={row['stale_discarded']} canc={row['cancelled']} eq={row['exact_quote_completed']} snap_rej={row['snapshot_rejected']}")
    print(f"  by_rev={row['accepted_by_revision']} by_cert={row['accepted_by_certified_snapshot']} rev_adv={row['rev_advanced']}")
    print(f"  SPAN GUARD: captured={row['p8_captured']} certified={row['p8_certified']} started={row['p8_eq_started']} completed={row['p8_eq_completed']} (ok={row['p8_eq_success']} fail={row['p8_eq_failure']})")
    print(f"  best_gross={row['best_gross']} gross+={row['gross_positive']} net+={row['net_positive']} inv={row['accounting_invariant_holds']}/{row['lifecycle_invariant']}")
    print(f"  latency: cap_p50={row['capture_p50_us']}us cert_p50={row['cert_p50_us']}us eq_p50={row['eq_p50_us']}us batch_p50={row['batch_p50_us']}us")
    print(f"  ws_health={row['ws_health']} slot_skew_max={row['slot_skew_max']} missing={row['missing_total']}")
    print(f"  terminal={row['terminal_reasons']}")

(art / "unified-extract.json").write_text(json.dumps(out, indent=2), encoding="utf-8")

pats = [re.compile(p, re.I) for p in [r"api[-_]?key=[A-Za-z0-9_\-]{8,}", r"sk_[A-Za-z0-9_\-]{12,}", r"Bearer\s+[A-Za-z0-9_\-\.]{16,}"]]
hits = []
for f in art.iterdir():
    if f.is_file() and f.suffix in (".log", ".json"):
        t = f.read_text(encoding="utf-8", errors="ignore")
        for p in pats:
            if p.search(t):
                hits.append((f.name, p.pattern))
print("SECRET_SCAN_HITS:", hits)
