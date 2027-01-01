#!/usr/bin/env python3
"""Extract Phase 15 metrics from the three live shadow reports and logs."""
import json
import re
from pathlib import Path

ART = Path(__file__).resolve().parent
RUNS = ["runA-curated", "runB-targeted", "runC-targeted"]


def main():
    out = {}
    for name in RUNS:
        rp = ART / f"{name}-report.json"
        if not rp.exists():
            continue
        d = json.loads(rp.read_text(encoding="utf-8"))
        ha = d.get("harvest_accounting", {})
        p8 = d.get("phase8_immutable_snapshot_metrics", {})
        ft = d.get("priority_fee_telemetry", {})
        lc = d.get("candidate_lifecycle", {})
        sl = d.get("stage_latency", {})
        re_eff = d.get("rpc_efficiency", {})

        best_gross = None
        best_net = None
        for eq in d.get("exact_quote_evaluations", []):
            g = eq.get("gross_profit_in_loan_mint_raw")
            if g is not None:
                try:
                    gi = int(g)
                    if best_gross is None or gi > int(best_gross):
                        best_gross = str(gi)
                except ValueError:
                    pass
            n = eq.get("net_profit_raw")
            if n is not None:
                try:
                    ni = int(n)
                    if best_net is None or ni > int(best_net):
                        best_net = str(ni)
                except ValueError:
                    pass

        stderr = (ART / f"{name}.stderr.log").read_text(encoding="utf-8", errors="ignore")
        stdout = (ART / f"{name}.stdout.log").read_text(encoding="utf-8", errors="ignore")
        slot_stall_warnings = len(re.findall(r"slot stall detected", stderr + stdout, re.I))
        unclassified_errors = len(re.findall(r"code=unclassified", stderr + stdout))
        prewarm_lines = [l for l in stderr.splitlines() if "Fee oracle pre-warm:" in l]

        p8_funnel = p8.get("funnel", {})
        p8_quote = p8.get("quote", {})
        p8_snap = p8.get("snapshot", {})

        out[name] = {
            "candidates": d.get("candidate_route_count"),
            "monitored_pools": d.get("monitored_pool_count"),
            "harvested": ha.get("harvested"),
            "accepted": ha.get("accepted"),
            "stale_discarded": ha.get("stale_discarded"),
            "stale_discard_reasons": ha.get("stale_discard_reasons", {}),
            "fee_incomplete_reasons": ha.get("fee_incomplete_reasons", {}),
            "cancelled": ha.get("cancelled"),
            "exact_quote_completed": ha.get("exact_quote_completed"),
            "snapshot_rejected": ha.get("snapshot_rejected"),
            "gross_positive": ha.get("gross_positive"),
            "net_positive": ha.get("net_positive"),
            "fee_incomplete": ha.get("fee_incomplete"),
            "accounting_invariant_holds": ha.get("accounting_invariant_holds"),
            "lifecycle_invariant": lc.get("invariant_holds"),
            "accepted_by_revision": d.get("quote_results_accepted_by_revision"),
            "accepted_by_certified_snapshot": d.get("quote_results_accepted_by_certified_snapshot"),
            "p8_captured": p8_funnel.get("candidates_snapshot_captured"),
            "p8_certified": p8_funnel.get("candidates_snapshot_certified"),
            "p8_eq_started": p8_funnel.get("candidates_exact_quote_started"),
            "p8_eq_completed": p8_funnel.get("candidates_exact_quote_completed"),
            "p8_eq_success": p8_funnel.get("candidates_exact_quote_success"),
            "p8_eq_failure": p8_funnel.get("candidates_exact_quote_failure"),
            "two_hop_quote_count": p8_quote.get("two_hop_quote_count"),
            "three_hop_quote_count": p8_quote.get("three_hop_quote_count"),
            "rev_advanced": p8_snap.get("snapshot_revision_advanced_after_capture"),
            "best_gross": best_gross,
            "best_net": best_net,
            "fee_telemetry": ft,
            "prewarm_log": prewarm_lines,
            "slot_stall_warnings": slot_stall_warnings,
            "unclassified_errors": unclassified_errors,
            "terminal_reasons": ha.get("terminal_reasons", {}),
            "capture_p50_us": (p8_snap.get("snapshot_capture_latency_us") or {}).get("p50"),
            "cert_p50_us": (p8_snap.get("snapshot_certification_latency_us") or {}).get("p50"),
            "eq_p50_us": (p8_quote.get("exact_quote_latency_us") or {}).get("p50"),
            "batch_p50_us": ((sl.get("account_batch_fetch_rpc_us") or {}).get("p50")),
            "rpc_efficiency": re_eff,
        }
    (ART / "phase15-extract.json").write_text(json.dumps(out, indent=2), encoding="utf-8")
    print(json.dumps(out, indent=2))


if __name__ == "__main__":
    main()
