"""Read-only Phase-3 probes. Never prints RPC URLs or keys.

1) Kamino: list primary-market reserve addresses via the public Kamino
   API -> printed as RESERVES_CSV=... for the Rust adapter-decode probe.
2) ANT/NVDAx mints: getAccountInfo via configured RPC (owner/decimals/slot),
   plus bounded Data-API pool scans (Meteora DLMM/DAMM-V2 datapi +
   Raydium api-v3 list) filtered client-side by mint pair.
"""
import base64
import json
import os
import time
import urllib.request
import urllib.error


def load_env(path=".env"):
    env = dict(os.environ)
    try:
        for line in open(path, encoding="utf-8", errors="replace"):
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            k, v = line.split("=", 1)
            env.setdefault(k.strip(), v.strip().strip('"'))
    except FileNotFoundError:
        pass
    return env


def http_get_json(url, timeout=30):
    req = urllib.request.Request(url, headers={"User-Agent": "phase3-readonly-probe"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


def rpc(env, method, params):
    url = env.get("RPC_HTTP_URL") or env.get("HELIUS_RPC_URL") or env.get("SOLANA_RPC_URL")
    if not url:
        raise RuntimeError("no RPC url configured")
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    req = urllib.request.Request(url, data=body, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=30) as r:
        out = json.load(r)
    if "error" in out:
        raise RuntimeError(f"rpc error {out['error'].get('code')}")
    return out["result"]


def host_label(url):
    try:
        return url.split("/")[2].split("?")[0].split(":")[0]
    except Exception:
        return "configured"


def kamino_reserves():
    markets = http_get_json("https://api.kamino.finance/v2/kamino-market?env=mainnet-beta")
    primary = [m for m in markets if m.get("isPrimary")]
    print(f"kamino primary_markets={[(m.get('name'), m.get('lendingMarket')) for m in primary]}")
    addrs = []
    for m in primary:
        mid = m.get("lendingMarket")
        try:
            rows = http_get_json(f"https://api.kamino.finance/kamino-market/{mid}/reserves/metrics?env=mainnet-beta")
        except Exception as e:
            print(f"kamino metrics failed market={m.get('name')} err={type(e).__name__}")
            continue
        if isinstance(rows, dict):
            rows = rows.get("reserves") or []
        for row in rows or []:
            addr = row.get("reserveAccount") or row.get("address") or row.get("reserve")
            if addr:
                addrs.append(addr)
                print(f"kamino reserve market={m.get('name')} address={addr} mint_keys={[k for k in row.keys() if 'mint' in k.lower() or 'symbol' in k.lower()]}")
    print("RESERVES_CSV=" + ",".join(sorted(set(addrs))))


ANT = "ANTBTZQ1EUuTxUs3tfeampxdqTWPHmwyJmcWj4xoAyNe"
NVDAX = "Xsc9qvGR1efVDFGLrVsmkzv3qi45LTBjeUKSPmx9qEh"
USDC = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
WSOL = "So11111111111111111111111111111111111111112"


def mint_check(env, label, mint):
    try:
        res = rpc(env, "getAccountInfo", [mint, {"encoding": "base64", "commitment": "confirmed"}])
        val = res.get("value") if res else None
        slot = res.get("context", {}).get("slot") if res else None
        if val is None:
            print(f"mint {label} {mint} exists=False slot={slot}")
            return
        data = base64.b64decode(val["data"][0]) if val.get("data") else b""
        decimals = data[44] if len(data) > 44 else None
        print(f"mint {label} {mint} exists=True owner={val.get('owner')} decimals={decimals} len={len(data)} slot={slot}")
    except Exception as e:
        print(f"mint {label} {mint} check_failed={type(e).__name__}")


def scan_datapi(base, pair_a, pair_b, pages=6):
    hits = []
    scanned = 0
    for page in range(1, pages + 1):
        try:
            body = http_get_json(f"{base}?page={page}&page_size=100", timeout=30)
        except Exception as e:
            print(f"datapi {base} page={page} failed={type(e).__name__}")
            break
        rows = body.get("data") or body.get("pools") or (body if isinstance(body, list) else [])
        if not rows:
            break
        scanned += len(rows)
        for row in rows:
            if not isinstance(row, dict):
                continue
            text = json.dumps(row)
            if pair_a in text and pair_b in text:
                addr = row.get("address") or row.get("pool_address") or row.get("id")
                mints = [row.get(k) for k in ("token_x_mint", "token_y_mint", "token_a_mint", "token_b_mint", "mintA", "mintB")]
                hits.append((addr, [m for m in mints if m]))
        if len(rows) < 100:
            break
        time.sleep(0.15)
    return scanned, hits


def main():
    env = load_env()
    url = env.get("RPC_HTTP_URL") or env.get("HELIUS_RPC_URL") or ""
    print(f"rpc_host={host_label(url)}")
    try:
        slot = rpc(env, "getSlot", [{"commitment": "confirmed"}])
        print(f"rpc_slot={slot}")
    except Exception as e:
        print(f"rpc_slot_failed={type(e).__name__}")
    kamino_reserves()
    mint_check(env, "ANT", ANT)
    mint_check(env, "NVDAx", NVDAX)
    for label, a, b in [("ANT/USDC", ANT, USDC), ("NVDAx/SOL", NVDAX, WSOL)]:
        for base in ["https://dlmm.datapi.meteora.ag/pools", "https://damm-v2.datapi.meteora.ag/pools"]:
            scanned, hits = scan_datapi(base, a, b)
            print(f"pair {label} source={base} scanned_first_pages={scanned} hits={hits[:5]}")
        # Raydium api-v3 list (liquidity-sorted; bounded pages)
        scanned, hits = 0, []
        for page in range(1, 4):
            try:
                body = http_get_json(f"https://api-v3.raydium.io/pools/info/list?poolType=all&poolSortField=liquidity&sortType=desc&pageSize=100&page={page}")
            except Exception as e:
                print(f"pair {label} raydium page={page} failed={type(e).__name__}")
                break
            rows = (body.get("data") or {}).get("data") or []
            scanned += len(rows)
            for row in rows:
                text = json.dumps(row)
                if a in text and b in text:
                    hits.append((row.get("id"), row.get("programId")))
            time.sleep(0.15)
        print(f"pair {label} source=raydium-api-v3 scanned={scanned} hits={hits[:5]}")


if __name__ == "__main__":
    main()
