"""Phase 21 offline MAX_PRICE_IMPACT_BPS sensitivity (no parameter change).

Source: Phase 19 run reports' latest-per-route exact evaluations that carry
a completed quote (gross_profit_raw present). The 44 Phase 19 completed
quotes' impact values were not recorded (recorder key bug, fixed in
Phase 21), so this recorded subset is used with explicit caveats:
- quotes were sized under the live 50 bps cap, so thresholds above 50 bps
  cannot admit unrecorded candidates here (a live re-run would re-size
  loan amounts downward, changing outputs);
- this is an admission analysis of the recorded set, NOT a re-run.
"""
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
P19 = ROOT / "artifacts" / "phase19-opportunity-intelligence-20261231"
OUT = ROOT / "artifacts" / "phase21-market-coverage-20261231" / "impact_sensitivity.json"

rows = []
for run in ["runA-curated", "runB-targeted", "runC-targeted"]:
    report = json.loads((P19 / f"{run}-report.json").read_text(encoding="utf-8"))
    for ev in report.get("exact_quote_evaluations") or []:
        if ev.get("gross_profit_raw") is None:
            continue
        rows.append(
            {
                "run": run,
                "status": ev.get("status"),
                "route_price_impact_bps": ev.get("route_price_impact_bps"),
                "max_price_impact_bps": ev.get("max_price_impact_bps"),
                "gross_profit_raw": int(ev["gross_profit_raw"]),
                "net_profit_raw": None
                if ev.get("net_profit_raw") is None
                else int(ev["net_profit_raw"]),
                "costs_complete": bool(ev.get("costs_complete")),
                "loan_amount_raw": ev.get("loan_amount_raw"),
                "output_raw": ev.get("output_raw"),
            }
        )

thresholds = [25, 50, 75, 100]
sensitivity = []
for t in thresholds:
    admitted = [
        r
        for r in rows
        if r["route_price_impact_bps"] is not None and r["route_price_impact_bps"] <= t
    ]
    sensitivity.append(
        {
            "max_price_impact_bps": t,
            "recorded_quotes_admitted": len(admitted),
            "gross_positive": sum(1 for r in admitted if r["gross_profit_raw"] > 0),
            "fee_complete": sum(1 for r in admitted if r["costs_complete"]),
            "fee_complete_net_positive": sum(
                1
                for r in admitted
                if r["costs_complete"]
                and r["net_profit_raw"] is not None
                and r["net_profit_raw"] > 0
            ),
            "best_gross_raw": max((r["gross_profit_raw"] for r in admitted), default=None),
        }
    )

payload = {
    "method": "offline admission analysis of recorded Phase 19 completed evaluations; MAX_PRICE_IMPACT_BPS unchanged (50)",
    "caveats": [
        "Recorded quotes were sized under the live 50 bps cap; thresholds above 50 bps cannot admit unrecorded candidates in this dataset (live re-sizing would shrink loan amounts and change outputs).",
        "Phase 19 recorder dropped price_impact/output on event records (fixed Phase 21); impacts here come from run-report latest-per-route evaluations only.",
        "Phase 20 verified all 44 Phase 19 completed quotes were gross-negative, so no threshold admits a gross-positive recorded quote.",
    ],
    "recorded_completed_evaluations": rows,
    "sensitivity": sensitivity,
    "phase19_aggregate_completed_quotes": 44,
    "phase19_aggregate_gross_positive": 0,
    "phase19_aggregate_fee_complete": 15,
}
OUT.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
print(f"wrote {OUT} rows={len(rows)}")
for s in sensitivity:
    print(s)
