#!/usr/bin/env python3
"""Phase 6 identical-workload RPC provider benchmark (read-only).
Labels providers by host only; never emits URLs, keys, or secrets.
Separate buckets per (provider, method, batch_size). Sequential per provider.
"""
import base64, hashlib, json, re, statistics, sys, time, urllib.request, urllib.error
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ENV_PATH = ROOT / ".env"
OUT = Path(__file__).with_name("provider-benchmark.json")

def load_env(p):
    env = {}
    for line in p.read_text(encoding="utf-8", errors="ignore").splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        env[k.strip()] = v.strip().strip('"').strip("'")
    return env

def resolve(v, env, depth=0):
    if depth > 3 or not v:
        return v or ""
    def repl(m):
        return resolve(env.get(m.group(1), ""), env, depth + 1)
    return re.sub(r"\$\{?([A-Z_][A-Z_0-9]*)\}?", repl, v)

WSOL = "So11111111111111111111111111111111111111112"
CLOCK = "SysvarC1ock11111111111111111111111111111111"
def b58encode(b: bytes) -> str:
    alpha = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
    n = int.from_bytes(b, "big"); s = ""
    while n: n, r = divmod(n, 58); s = alpha[r] + s
    pad = 0
    for c in b:
        if c == 0: pad += 1
        else: break
    return "1" * pad + s

def fixed_keys(n):
    keys = [WSOL, CLOCK]
    i = 0
    while len(keys) < n:
        keys.append(b58encode(hashlib.sha256(f"phase6-bench-{i}".encode()).digest())); i += 1
    return keys[:n]

def host_label(url):
    m = re.match(r"https?://([^/?#]+)", url or "")
    return m.group(1) if m else "unknown"

def percentile(sorted_vals, p):
    if not sorted_vals: return None
    k = max(0, min(len(sorted_vals) - 1, int(round((p / 100.0) * len(sorted_vals))) - 1)) if len(sorted_vals) > 1 else 0
    # nearest-rank
    idx = max(0, int(-(-p * len(sorted_vals) // 100)) - 1)
    return round(sorted_vals[min(idx, len(sorted_vals) - 1)], 3)

def post(url, payload, timeout=10.0):
    body = json.dumps(payload).encode()
    req = urllib.request.Request(url, data=body, headers={"Content-Type": "application/json"})
    t0 = time.monotonic()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            data = r.read()
            return {"ms": (time.monotonic() - t0) * 1000, "http": r.status, "bytes": len(data), "json": json.loads(data or b"{}")}
    except urllib.error.HTTPError as e:
        try: data = e.read()
        except Exception: data = b""
        return {"ms": (time.monotonic() - t0) * 1000, "http": e.code, "bytes": len(data), "json": {}}
    except Exception as e:
        return {"ms": (time.monotonic() - t0) * 1000, "http": 0, "bytes": 0, "json": {}, "error": type(e).__name__}

def summarize(samples):
    ok = [s for s in samples if s["http"] == 200 and isinstance(s["json"], dict) and "result" in s["json"] and "error" not in s["json"]]
    lats = sorted(s["ms"] for s in ok)
    return {
        "n": len(samples), "success": len(ok),
        "success_rate": round(len(ok) / len(samples), 4) if samples else 0,
        "timeout_or_transport": sum(1 for s in samples if s["http"] == 0),
        "http_429": sum(1 for s in samples if s["http"] == 429),
        "http_403": sum(1 for s in samples if s["http"] == 403),
        "http_other_error": sum(1 for s in samples if s["http"] not in (0, 200, 429, 403)),
        "rpc_error_response": sum(1 for s in samples if s["http"] == 200 and "error" in s["json"]),
        "p50_ms": percentile(lats, 50), "p95_ms": percentile(lats, 95), "p99_ms": percentile(lats, 99),
        "min_ms": round(lats[0], 3) if lats else None, "max_ms": round(lats[-1], 3) if lats else None,
        "mean_resp_bytes": round(statistics.mean([s["bytes"] for s in ok]), 1) if ok else None,
        "context_slots": [s["json"]["result"].get("context", {}).get("slot") for s in ok if isinstance(s["json"].get("result"), dict) and "context" in s["json"]["result"]][:3],
    }

def main():
    env = load_env(ENV_PATH)
    urls = []
    for key in ["RPC_HTTP_URL", "RPC_HTTP_FALLBACK_URLS", "SOLANA_RPC_PRIMARY", "SOLANA_RPC_URL",
                "SOLANA_MAINNET_RPC_FALLBACK", "ALCHEMY_RPC_URL", "HELIUS_RPC_URL",
                "SOLANA_RPC_FALLBACK_URLS", "ONFINALITY_RPC_URL"] + [f"SOLANA_RPC_FALLBACK_{i}" for i in range(1, 9)]:
        raw = resolve(env.get(key, ""), env)
        for part in raw.split(","):
            part = part.strip()
            if part.startswith("http") and part not in urls:
                urls.append(part)
    print(f"unique_http_providers={len(urls)} hosts={[host_label(u) for u in urls]}", flush=True)
    workloads = []
    for bs in (10, 50, 100):
        workloads.append((f"getMultipleAccounts_batch{bs}", "getMultipleAccounts",
                          lambda bs=bs: {"jsonrpc": "2.0", "id": 1, "method": "getMultipleAccounts",
                                         "params": [fixed_keys(bs), {"encoding": "base64", "commitment": "processed"}]}, 5))
    workloads.append(("getAccountInfo_single_clock", "getAccountInfo",
                      lambda: {"jsonrpc": "2.0", "id": 1, "method": "getAccountInfo",
                               "params": [CLOCK, {"encoding": "base64", "commitment": "processed"}]}, 5))
    workloads.append(("getRecentPrioritizationFees_wsol", "getRecentPrioritizationFees",
                      lambda: {"jsonrpc": "2.0", "id": 1, "method": "getRecentPrioritizationFees", "params": [[WSOL]]}, 5))
    results = []
    started = datetime.now(timezone.utc).isoformat()
    for url in urls:
        host = host_label(url)
        wls = list(workloads)
        if "helius" in host:
            wls.append(("getPriorityFeeEstimate_wsol", "getPriorityFeeEstimate",
                        lambda: {"jsonrpc": "2.0", "id": 1, "method": "getPriorityFeeEstimate",
                                 "params": [{"accountKeys": [WSOL], "options": {"includeAllPriorityFeeLevels": True}}]}, 5))
        for name, method, make, n in wls:
            samples = []
            for _ in range(n):
                samples.append(post(url, make()))
            s = summarize(samples)
            s.update({"provider_host": host, "workload": name, "method": method})
            results.append(s)
            print(f"{host} {name}: success={s['success']}/{s['n']} p50={s['p50_ms']} p95={s['p95_ms']} 429={s['http_429']} 403={s['http_403']} transport={s['timeout_or_transport']}", flush=True)
    out = {"window_start_utc": started, "window_end_utc": datetime.now(timezone.utc).isoformat(),
           "provider_count": len(urls), "note": "Identical sequential workloads per provider; buckets separated by method+batch size; host labels only.",
           "results": results}
    OUT.write_text(json.dumps(out, indent=2), encoding="utf-8")
    print(f"wrote {OUT}")

if __name__ == "__main__":
    main()
