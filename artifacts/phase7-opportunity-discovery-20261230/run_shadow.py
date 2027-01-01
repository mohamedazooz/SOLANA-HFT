#!/usr/bin/env python3
"""Phase 6 shadow runner: 3 comparable runs, forced safe env, sanitized logs.
Process-env overrides only; .env file is never edited. SCAN_SIMULATE forced 0,
no signing/submission possible in shadow mode."""
import json, os, re, subprocess, sys, time
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ART = Path(__file__).resolve().parent
BIN = ROOT / "target" / "release" / "scan_multi.exe"

def scrub(text: str) -> str:
    # Keep scheme://host only; drop paths/query (api keys live there).
    text = re.sub(r"https?://[^\s\"'\])}>]+", lambda m: (m.group(0).split("?")[0].rstrip("/").split("/")[0] + "://" + m.group(0).split("://", 1)[-1].split("/")[0]), text)
    text = re.sub(r"wss?://[^\s\"'\])}>]+", lambda m: "wss://" + m.group(0).split("://", 1)[-1].split("/")[0], text)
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
        report_rel = f"artifacts\\phase7-opportunity-discovery-20261230\\{name}-report.json"
        env = dict(os.environ)
        env.pop("SCAN_PRIORITY_FEE_SYNC_TIMEOUT_MS", None)  # Phase 5-comparable 400ms default
        env.update({
            "APP_MODE": "shadow", "CONFIG_PROFILE": "shadow",
            "ENABLE_LIVE_SUBMIT": "false", "SIGNER_BACKEND": "disabled",
            "SOLANA_CLUSTER": "mainnet-beta", "SCAN_SIMULATE": "0",
            "SCAN_WATCH_SECONDS": "120", "SCAN_FINAL_DRAIN_TIMEOUT_SECONDS": "45",
            "SCAN_FEE_DIAGNOSTIC_PROBE": "1", "SCAN_REPORT_FILE": report_rel,
            **extra,
        })
        print(f"=== {name} start {datetime.now(timezone.utc).isoformat()}", flush=True)
        t0 = time.monotonic()
        start = datetime.now(timezone.utc)
        with open(ART / f"{name}.stdout.log", "wb") as out, open(ART / f"{name}.stderr.log", "wb") as err:
            proc = subprocess.run([str(BIN)], cwd=ROOT, env=env, stdout=out, stderr=err, timeout=900)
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
                for k in ("simulation_enabled", "service_mode", "cluster", "monitored_pool_count",
                          "candidate_route_count", "harvest_accounting", "rpc_efficiency",
                          "stage0_mint_hygiene", "worker_utilization", "fee_diagnostic_probe",
                          "priority_fee_telemetry", "rpc_singleflight_and_concurrency",
                          "stage_latency", "quote_scheduler"):
                    if k in d:
                        headline[k] = d[k]
                rp.write_text(scrub(rp.read_text(encoding="utf-8")), encoding="utf-8")
            except Exception as e:
                headline = {"report_parse_error": type(e).__name__}
        entry = {
            "run": name, "start_utc": start.isoformat(), "end_utc": end.isoformat(),
            "elapsed_s": round(elapsed, 2), "exit_code": proc.returncode,
            "process_config": {k: env[k] for k in sorted(env) if k in (
                "APP_MODE", "CONFIG_PROFILE", "ENABLE_LIVE_SUBMIT", "SCAN_FEE_DIAGNOSTIC_PROBE",
                "SCAN_FINAL_DRAIN_TIMEOUT_SECONDS", "SCAN_INVENTORY_MODE", "SCAN_SIMULATE",
                "SCAN_WATCH_SECONDS", "SIGNER_BACKEND", "SOLANA_CLUSTER",
                "SCAN_CURATED_MARKETS", "SCAN_REPORT_FILE", "SCAN_PRIORITY_FEE_SYNC_TIMEOUT_MS")},
            "headline": headline,
        }
        metadata = [m for m in metadata if m.get("run") != name] + [entry]
        meta_path.write_text(json.dumps(metadata, indent=2), encoding="utf-8")
        print(f"=== {name} exit={proc.returncode} elapsed={elapsed:.1f}s", flush=True)
    print("done")

if __name__ == "__main__":
    main()
