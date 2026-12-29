#!/usr/bin/env python3
"""Extract exact-quote economics from EXISTING files only. No network.
Output: exact_candidates.csv/json, jsonl20261229_summary.json, temp_inventory_summary.json (if present)."""
import json, os, collections, csv, datetime
ROOT=os.path.abspath(os.path.join(os.path.dirname(__file__),"..","..")); OUT=os.path.dirname(os.path.abspath(__file__))
B58="123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
def b58(b):
    if isinstance(b,list): b=bytes(b)
    if not isinstance(b,(bytes,bytearray)): return str(b)
    n=int.from_bytes(b,"big") if b else 0; s=""
    while n: n,r=divmod(n,58); s=B58[r]+s
    return "1"*(len(b)-len(b.lstrip(b"\x00")))+(s or "")
KNOWN={"So11111111111111111111111111111111111111112":"SOL/WSOL","EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v":"USDC","Es9eMFrzyRFHEB4YoeqS5XeXB16BTTajZu65dKjSe2":"USDT"}
def lab(m): return KNOWN.get(m,m[:8]+"…" if m else m)
def dec(v):
    if isinstance(v,list) and v and isinstance(v[0],int) and len(v)==32: return b58(v)
    return v
def num(v):
    if isinstance(v,bool): return None
    if isinstance(v,(int,float)): return v
    if isinstance(v,str):
        try: return int(v)
        except Exception:
            try: return float(v)
            except Exception: return None
    return None
def reason_prefix(r):
    if not r: return ""
    r=str(r)
    for p in ["optimizer: no feasible","Kamino WSOL valuation failed","snapshot: snapshot stale","live account state is uncertain","protocol:"]:
        if r.startswith(p): return p+"…"
    return r[:120]

rows=[]
FILES=["artifacts/mainnet-shadow-postfix-20261227.json","artifacts/local-shadow-watch-full-20261223.json",
"artifacts/dlmm-2pool-scan2-20261223.json","artifacts/meteora-2pool-scan-20261223.json",
"artifacts/mainnet-targeted-pair-report-postpatch-20261217.json","artifacts/mainnet-targeted-pair-report-20261217.json",
"artifacts/mainnet-targeted-pair-report-freshness30s-20261217.json","artifacts/mainnet-targeted-pair-report-diagnostics-20261217.json"]
FIELDS=["status","reason","loan_mint","pool_a","pool_b","pool_a_dex","pool_b_dex","best_evaluated_loan_amount_raw",
"effective_max_borrow_amount_raw","flash_loan_fee_raw","base_fee_lamports","jito_tip_lamports","network_fee_lamports",
"priority_fee_lamports","leg_a_amount_out_raw","leg_b_amount_out_raw","gross_edge_bps","after_modeled_costs_edge_bps",
"net_profit_raw","profit_after_modeled_costs_raw","gross_profit_raw","quote_slot","all_quote_accounts_same_slot",
"max_price_impact_bps","max_price_impact_limit_bps","costs_complete","exact_quote_attempted","flash_reserve_available_raw"]
repo_candidate_pools=set()
for rp in FILES:
    p=os.path.join(ROOT,rp)
    if not os.path.exists(p): continue
    d=json.load(open(p,encoding="utf-8",errors="replace"))
    for r in (d.get("candidate_routes") or []):
        if isinstance(r,dict):
            for k in ("pool_a","pool_b"):
                if r.get(k): repo_candidate_pools.add(b58(r[k]))
    for e in (d.get("exact_quote_evaluations") or []):
        if not isinstance(e,dict): continue
        row={"file":rp}
        for k in FIELDS:
            v=e.get(k); v=dec(v)
            if k=="loan_mint" and v: v=f"{v} ({lab(str(v))})"
            row[k]=v
        # any net-like numeric keys not in FIELDS
        for k,v in e.items():
            if "net" in k.lower() or "profit" in k.lower():
                if k not in row: row[k]=v
        rows.append(row)
# sort: those with after-cost edge (bps) descending = closest to profitable; net raw descending secondary
def keyf(r):
    e=r.get("after_modeled_costs_edge_bps"); return (e if isinstance(e,(int,float)) else -10**18)
rows_sorted=sorted(rows,key=keyf,reverse=True)
with open(os.path.join(OUT,"exact_candidates.csv"),"w",newline="",encoding="utf-8") as f:
    keys=["file"]+[k for k in FIELDS if k!="file"]
    w=csv.DictWriter(f,fieldnames=keys,extrasaction="ignore"); w.writeheader(); w.writerows(rows_sorted)
with open(os.path.join(OUT,"exact_candidates.json"),"w",encoding="utf-8") as f: json.dump(rows_sorted,f,indent=1,default=str)

# ---- 2026-12-29 JSONL route_reevaluated ----
jj={"events":collections.Counter(),"status":collections.Counter(),"reason_prefix":collections.Counter(),
    "top_by_net_after_costs":[],"top_by_gross":[],"any_positive_after_costs":0,"fee_snapshot_sample":None,
    "heartbeats":[],"slots":[],"best_loan_examples":[]}
recs=[]
for line in open(os.path.join(ROOT,"artifacts/shadow-2hop-targeted-20261229.jsonl"),encoding="utf-8",errors="replace"):
    if not line.startswith("{"): continue
    try: o=json.loads(line)
    except Exception: continue
    jj["events"][o.get("event","?")]+=1
    if o.get("event")=="route_reevaluated":
        jj["status"][str(o.get("status"))]+=1; jj["reason_prefix"][reason_prefix(o.get("rejection_reason") or o.get("reason"))]+=1
        if isinstance(o.get("slot"),int): jj["slots"].append(o["slot"])
        if o.get("fee_snapshot") and jj["fee_snapshot_sample"] is None: jj["fee_snapshot_sample"]=o.get("fee_snapshot")
        rec=dict(o); recs.append(rec)
        v=num(o.get("profit_after_modeled_costs_raw"))
        if v is not None and v>0: jj["any_positive_after_costs"]+=1
    if o.get("event")=="scanner_heartbeat":
        jj["heartbeats"].append(o)
def slim(r):
    ks=["route_index","slot","status","reason","best_evaluated_loan_amount_raw","effective_max_borrow_amount_raw",
        "gross_profit_raw","profit_after_modeled_costs_raw","net_profit_raw","profit_currency","profit_currency_decimals",
        "flash_loan_fee_in_loan_mint_raw","network_fee_lamports","priority_fee_lamports","jito_tip_lamports",
        "trading_net_profit_lamports","max_price_impact_bps","max_price_impact_limit_bps","effective_flash_loan_fee_sf"]
    return {k:r.get(k) for k in ks}
with_net=[r for r in recs if num(r.get("profit_after_modeled_costs_raw")) is not None]
jj["top_by_net_after_costs"]=[slim(r) for r in sorted(with_net,key=lambda r:-num(r["profit_after_modeled_costs_raw"]))[:15]]
with_gross=[r for r in recs if num(r.get("gross_profit_raw")) is not None]
jj["top_by_gross"]=[slim(r) for r in sorted(with_gross,key=lambda r:-num(r["gross_profit_raw"]))[:15]]
jj["n_route_reevaluated_with_net"]=len(with_net); jj["n_with_gross"]=len(with_gross)
if jj["slots"]: jj["slot_min"]=min(jj["slots"]); jj["slot_max"]=max(jj["slots"])
last_hb=jj["heartbeats"][-1] if jj["heartbeats"] else {}
jj["final_candidate_lifecycle"]=last_hb.get("candidate_lifecycle")
jj["final_pool_retention"]=last_hb.get("pool_retention")
jj["final_discovery_funnel_pools_venues"]={k:v.get("venues") for k,v in [("x",last_hb.get("discovery_funnel_pools") or {})]}
jj["final_scheduler"]=last_hb.get("quote_scheduler")
jj["heartbeats"]=[{"timestamp_unix_ns":h.get("timestamp_unix_ns"),"candidate_lifecycle":h.get("candidate_lifecycle"),
  "pool_retention":h.get("pool_retention"),"queued_exact_quotes":h.get("queued_exact_quotes"),
  "quote_jobs_submitted":h.get("quote_jobs_submitted")} for h in jj["heartbeats"]]
for k in ["events","status","reason_prefix"]: jj[k]=dict(jj[k].most_common(40))
with open(os.path.join(OUT,"jsonl20261229_summary.json"),"w",encoding="utf-8") as f: json.dump(jj,f,indent=1,default=str)
with open(os.path.join(OUT,"route_reevaluated_20261229.csv"),"w",newline="",encoding="utf-8") as f:
    ks=["route_index","slot","status","reason","best_evaluated_loan_amount_raw","effective_max_borrow_amount_raw","gross_profit_raw","profit_after_modeled_costs_raw","net_profit_raw","profit_currency","profit_currency_decimals","flash_loan_fee_in_loan_mint_raw","network_fee_lamports","priority_fee_lamports","jito_tip_lamports","trading_net_profit_lamports","max_price_impact_bps"]
    w=csv.DictWriter(f,fieldnames=ks,extrasaction="ignore"); w.writeheader()
    for r in sorted(recs,key=lambda r:-(num(r.get("profit_after_modeled_costs_raw")) if num(r.get("profit_after_modeled_costs_raw")) is not None else -10**30)): w.writerow(slim(r))

# ---- TEMP targeted inventory (local, pre-existing; read-only, counts only) ----
temp={"exists":False}
tp=os.path.join(os.environ.get("TEMP",""),"solana-hft-multi-dex-inventory.json")
if tp and os.path.exists(tp):
    temp["exists"]=True; temp["path"]=" %TEMP%\\solana-hft-multi-dex-inventory.json"; temp["bytes"]=os.path.getsize(tp)
    temp["mtime_utc"]=datetime.datetime.fromtimestamp(os.path.getmtime(tp),datetime.timezone.utc).isoformat()
    try:
        d=json.load(open(tp,encoding="utf-8",errors="replace"))
        pools=d if isinstance(d,list) else (d.get("pools") or [])
        temp["top_type"]=type(d).__name__; temp["pool_records"]=len(pools)
        if pools and isinstance(pools[0],dict): temp["sample_keys"]=sorted(pools[0].keys())
        bydex=collections.Counter(); pairs=collections.Counter(); seen={}
        for pool in pools:
            if not isinstance(pool,dict): continue
            dex=pool.get("dex") or pool.get("venue"); bydex[str(dex)]+=1
            mx=pool.get("mint_x") or pool.get("token_x") or pool.get("mintA"); my=pool.get("mint_y") or pool.get("token_y") or pool.get("mintB")
            if mx and my: pairs["|".join(sorted([str(mx),str(my)]))]+=1
        temp["by_dex"]=dict(bydex); temp["distinct_pairs"]=len(pairs)
        temp_keys={str(x.get("key")) for x in pools if isinstance(x,dict) and x.get("key")}
        temp["overlap_with_repo_candidate_route_pools"]=len(temp_keys & repo_candidate_pools)
        temp["repo_candidate_route_pools_total"]=len(repo_candidate_pools)
        temp["top_pairs"]=[{"pair":f"{lab(p.split('|')[0])}|{lab(p.split('|')[1])}","full_pair":p,"pools":c} for p,c in pairs.most_common(15)]
        multi=sum(1 for c in pairs.values() if c>1); temp["pairs_with_multiple_pools"]=multi
    except Exception as e: temp["error"]=str(e)[:200]
with open(os.path.join(OUT,"temp_inventory_summary.json"),"w",encoding="utf-8") as f: json.dump(temp,f,indent=1,default=str)
print(json.dumps({"exact_rows":len(rows_sorted),"jsonl_status":jj["status"],"jsonl_reason_top":dict(list(jj["reason_prefix"].items())[:8]),
 "any_positive_after_costs_20261229":jj["any_positive_after_costs"],"temp_exists":temp["exists"],"temp_pools":temp.get("pool_records"),"temp_by_dex":temp.get("by_dex")},indent=1,default=str))
print("TOP exact by after-cost edge bps:")
for r in rows_sorted[:5]: print(r.get("file"),r.get("pool_a_dex"),r.get("pool_b_dex"),"edge_bps=",r.get("after_modeled_costs_edge_bps"),"gross_bps=",r.get("gross_edge_bps"),"best_loan=",r.get("best_evaluated_loan_amount_raw"),"flash=",r.get("flash_loan_fee_raw"),"base=",r.get("base_fee_lamports"),"jito=",r.get("jito_tip_lamports"),"loan=",r.get("loan_mint"),"slot=",r.get("quote_slot"))
print("TOP 20261229 by net_after_costs:")
for r in jj["top_by_net_after_costs"][:5]: print(r)
