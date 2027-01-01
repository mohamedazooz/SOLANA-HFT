#!/usr/bin/env python3
"""Phase 18 live mainnet shadow validation runner.
3 comparable runs (120s watch + 45s drain), forced safe env, sanitized logs,
and bounded JSONL opportunity event recording.
Process-env overrides only; .env file is never edited."""
import json
import os
import re
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ART = Path(__file__).resolve().parent
BIN = ROOT / "target" / "release" / "scan_multi.exe"


def scrub(text: str) -> str:
    text = re.sub(
        r"https?://[^\s\"'\])}>]+",
        lambda m: (
            m.group(0).split("?")[0].rstrip("/").split("/")[0]
            + "://"
            + m.group(0).split("://", 1)[-1].split("/")[0]
        ),
        text,
    )
    text = re.sub(
        r"wss?://[^\s\"'\])}>]+",
        lambda m: "wss://" + m.group(0).split("://", 1)[-1].split("/")[0],
        text,
    )
    text = re.sub(r"(api[-_]?key[=:\s])[^\s\"'&,}]+", r"\1<redacted>", text, flags=re.I)
    text = re.sub(r"sk_[A-Za-z0-9_\-]+", "<redacted>", text)
    return text


RUNS = [
    ("runA-curated", {"SCAN_CURATED_MARKETS": "1", "SCAN_INVENTORY_MODE": "targeted"}),
    ("runB-targeted", {"SCAN_CURATED_MARKETS": "0", "SCAN_INVENTORY_MODE": "targeted"}),
    ("runC-targeted", {"SCAN_CURATED_MARKETS": "0", "SCAN_INVENTORY_MODE": "targeted"}),
]


def main():
    only = sys.argv[1] if len(sys.argv) > 1 else None
    metadata = []
    meta_path = ART / "shadow-run-metadata.json"
    if meta_path.exists() and only:
        metadata = json.loads(meta_path.read_text(encoding="utf-8"))
    for name, extra in RUNS:
        if only and name != only:
            continue
        report_rel = f"artifacts\\phase18-opportunity-quality-capture-recording-20261231\\{name}-report.json"
        opp_log_rel = f"artifacts\\phase18-opportunity-quality-capture-recording-20261231\\{name}-opportunity_events.jsonl"
        opp_log_abs = ROOT / opp_log_rel
        if opp_log_abs.exists():
            opp_log_abs.unlink()
        env = dict(os.environ)
        env.pop("SCAN_PRIORITY_FEE_SYNC_TIMEOUT_MS", None)  # Comparable 400ms default
        env.update(
            {
                "APP_MODE": "shadow",
                "CONFIG_PROFILE": "shadow",
                "ENABLE_LIVE_SUBMIT": "false",
                "SIGNER_BACKEND": "disabled",
                "SOLANA_CLUSTER": "mainnet-beta",
                "MAX_SLOT_SKEW": "0",
                "SCAN_SIMULATE": "0",
                "SCAN_WATCH_SECONDS": "120",
                "SCAN_FINAL_DRAIN_TIMEOUT_SECONDS": "45",
                "SCAN_FEE_DIAGNOSTIC_PROBE": "1",
                "SCAN_NEGATIVE_ACCOUNT_TTL_MS": "30000",
                "SCAN_NEGATIVE_ACCOUNT_MAX_ENTRIES": "10000",
                "SCAN_FEE_CACHE_TTL_MS": "5000",
                "SCAN_FEE_REFRESH_BEFORE_EXPIRY_MS": "1500",
                "SCAN_FEE_REFRESH_JITTER_MS": "250",
                "SCAN_FEE_PREWARM_QUEUE_CAP": "32",
                "SCAN_SCHEDULER_2HOP_BUDGET_PCT": "70",
                "SCAN_OPPORTUNITY_LOG_PATH": opp_log_rel,
                "SCAN_REPORT_FILE": report_rel,
                **extra,
            }
        )
        print(f"=== {name} start {datetime.now(timezone.utc).isoformat()}", flush=True)
        t0 = time.monotonic()
        start = datetime.now(timezone.utc)
        with open(ART / f"{name}.stdout.log", "wb") as out, open(
            ART / f"{name}.stderr.log", "wb"
        ) as err:
            proc = subprocess.run(
                [str(BIN)], cwd=ROOT, env=env, stdout=out, stderr=err, timeout=900
            )
        elapsed = time.monotonic() - t0
        end = datetime.now(timezone.utc)
        for suffix in ("stdout", "stderr"):
            lp = ART / f"{name}.{suffix}.log"
            lp.write_text(scrub(lp.read_text(encoding="utf-8", errors="ignore")), encoding="utf-8")
        headline = {}
        rp = ART / f"{name}-report.json"
        if rp.exists():
            try:
                d = json.loads(rp.read_text(encoding="utf-8"))
                for k in (
                    "simulation_enabled",
                    "service_mode",
                    "cluster",
                    "monitored_pool_count",
                    "candidate_route_count",
                    "harvest_accounting",
                    "phase8_immutable_snapshot_metrics",
                    "quote_results_accepted_by_revision",
                    "quote_results_accepted_by_certified_snapshot",
                    "candidate_lifecycle",
                    "rpc_efficiency",
                    "fee_diagnostic_probe",
                    "priority_fee_telemetry",
                    "targeted_account_recovery",
                    "negative_account_cache",
                    "opportunity_recorder",
                    "opportunity_replay",
                    "route_funnel_by_hop_count",
                    "quote_scheduler",
                    "final_unique_route_status_counts",
                ):
                    if k in d:
                        headline[k] = d[k]
                rp.write_text(scrub(rp.read_text(encoding="utf-8")), encoding="utf-8")
            except Exception as e:
                headline = {"report_parse_error": type(e).__name__}
        entry = {
            "run": name,
            "start_utc": start.isoformat(),
            "end_utc": end.isoformat(),
            "elapsed_s": round(elapsed, 2),
            "exit_code": proc.returncode,
            "process_config": {
                k: env[k]
                for k in sorted(env)
                if k.startswith("SCAN_")
                or k
                in (
                    "APP_MODE",
                    "CONFIG_PROFILE",
                    "ENABLE_LIVE_SUBMIT",
                    "SIGNER_BACKEND",
                    "SOLANA_CLUSTER",
                    "MAX_SLOT_SKEW",
                )
            },
            "headline": headline,
        }
        metadata = [m for m in metadata if m.get("run") != name] + [entry]
        meta_path.write_text(json.dumps(metadata, indent=2), encoding="utf-8")
        print(f"=== {name} exit={proc.returncode} elapsed={elapsed:.1f}s", flush=True)
    print("done")


if __name__ == "__main__":
    main()
