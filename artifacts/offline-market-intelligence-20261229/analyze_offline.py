#!/usr/bin/env python3
"""Offline-only analysis of EXISTING local artifacts. No network, no writes outside out dir.
Normalization: WSOL mint So111...12 is canonical 'SOL/WSOL' (native SOL representation in pools);
USDC EPjFWdd5... named; all other mints kept as base58 address (no symbol guessing).
Pool pair key = sorted(mint_x,mint_y) with WSOL/SOL unified under So111 address itself.
Staleness: snapshot is stale for report-date (2026-12-29) purposes if its slot/timestamp
predates 2026-12-29T00:00 local; within-run slot spread uses each file's own max slot.
"""
import json, os, re, csv, collections, datetime, glob

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
OUT = os.path.dirname(os.path.abspath(__file__))
B58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
def b58(b):
    if isinstance(b, list): b = bytes(b)
    n = int.from_bytes(b, "big") if b else 0
    s = ""
    while n: n, r = divmod(n, 58); s = B58[r] + s
    pad = len(b) - len(b.lstrip(b"\x00"))
    return "1"*pad + (s or "")
KNOWN = {"So11111111111111111111111111111111111111112":"SOL/WSOL",
         "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v":"USDC",
         "Es9eMFrzyRFHEB4YoeqS5XeXB16BTTajZu65dKjSe2":"USDT"}
def label(m): return KNOWN.get(m, m[:6]+"…"+m[-4:] if len(m)>12 else m)
def pairkey(a,b_): return "|".join(sorted([a,b_]))

def rel(p): return os.path.relpath(p, ROOT).replace("\\","/")
def mtime(p): return datetime.datetime.fromtimestamp(os.path.getmtime(p), datetime.timezone.utc).isoformat()

# ---------- 1. file inventory ----------
inventory=[]
for pat in ["artifacts/**/*.json","artifacts/**/*.jsonl","artifacts/**/*.log","docs/reports/*.log","docs/reports/*.md"]:
    for p in glob.glob(os.path.join(ROOT,pat), recursive=True):
        if "offline-market-intelligence" in p: continue
        st=os.stat(p); rec=None; fmt=None
        try:
            if p.endswith(".jsonl"):
                n=ok=0
                with open(p,encoding="utf-8",errors="replace") as f:
                    for line in f:
                        if not line.strip(): continue
                        n+=1
                        try: json.loads(line); ok+=1
                        except Exception: pass
                rec=f"lines={n} json_ok={ok}"; fmt="jsonl(+header)"
            elif p.endswith(".json"):
                with open(p,encoding="utf-8",errors="replace") as f: d=json.load(f)
                fmt=type(d).__name__
                if isinstance(d,dict):
                    rec="keys="+str(len(d))
                    if "candidate_routes" in d: rec+=f" candidate_routes={len(d.get('candidate_routes') or [])}"
                    if "pools" in d: rec+=f" pools={len(d.get('pools') or [])} reserves={len(d.get('reserves') or [])}"
                elif isinstance(d,list): rec=f"len={len(d)}"
            elif p.endswith(".log"):
                with open(p,encoding="utf-8",errors="replace") as f: rec=f"lines={sum(1 for _ in f)}"
                fmt="log"
            else: fmt="md"
        except Exception as e: rec=f"ERR {e}"[:120]
        inventory.append({"path":rel(p),"bytes":st.st_size,"mtime_utc":mtime(p),"format":fmt,"records":rec})
inventory.sort(key=lambda x:-x["bytes"])
with open(os.path.join(OUT,"dataset_inventory.csv"),"w",newline="",encoding="utf-8") as f:
    w=csv.DictWriter(f,fieldnames=list(inventory[0])); w.writeheader(); w.writerows(inventory)

# ---------- 2. shadow/report JSONs ----------
REPORTS=["artifacts/shadow-2hop-targeted-20261229.jsonl","artifacts/mainnet-shadow-postfix-20261227.json",
 "artifacts/local-shadow-watch-full-20261223.json","artifacts/local-shadow-watch-smoke-20261223.json",
 "artifacts/dlmm-2pool-scan2-20261223.json","artifacts/meteora-2pool-scan-20261223.json",
 "artifacts/mainnet-targeted-pair-report-postpatch-20261217.json","artifacts/mainnet-targeted-pair-report-20261217.json",
 "artifacts/mainnet-targeted-pair-report-freshness30s-20261217.json","artifacts/mainnet-targeted-pair-report-diagnostics-20261217.json",
 "artifacts/mainnet-targeted-pair-inventory-20261217.json"]
summaries=[]; positive=[]; rejection_agg=collections.Counter(); rejection_by_file={}
pools_by_file={}; pair_poolcount=collections.Counter(); dex_pair=collections.Counter()
all_pools={}  # addr -> {dexes=set, files=set, pairs=set(String mints sorted)}
def reg_pool(addr,dex,pair,src):
    e=all_pools.setdefault(addr,{"dexes":set(),"files":set(),"pairs":set()})
    if dex: e["dexes"].add(dex)
    e["files"].add(src)
    if pair: e["pairs"].add(pair)

for rp in REPORTS:
    p=os.path.join(ROOT,rp)
    if not os.path.exists(p): continue
    s={"file":rp,"bytes":os.path.getsize(p),"mtime_utc":mtime(p)}
    try:
        if rp.endswith(".jsonl"):
            ev=collections.Counter(); n=ok=0; first_ts=last_ts=None; last=None; started=None
            rej=collections.Counter(); fb=collections.Counter()
            with open(p,encoding="utf-8",errors="replace") as f:
                for line in f:
                    line=line.strip()
                    if not line.startswith("{"): continue
                    try: o=json.loads(line)
                    except Exception: continue
                    n+=1; ev[o.get("event","?")]+=1
                    ts=o.get("timestamp_unix_ns")
                    if ts is not None:
                        first_ts=ts if first_ts is None else first_ts; last_ts=ts
                    if o.get("event")=="scanner_started": started=o
                    last=o
                    # harvest any rejection counters anywhere nested (top level only, bounded)
                    for k,v in o.items():
                        if isinstance(v,dict) and ("reject" in k or "funnel" in k or "status" in k):
                            for kk,vv in v.items():
                                if isinstance(vv,(int,float)): rej[f"{k}.{kk}"]+=vv
            s.update({"json_records":n,"events":dict(ev),"first_ts_ns":first_ts,"last_ts_ns":last_ts,
                      "started_inventory_coverage":(started or {}).get("inventory_coverage"),
                      "started_candidate_routes":(started or {}).get("candidate_routes"),
                      "started_pending":(started or {}).get("pending_exact_quote_routes"),
                      "last_event":(last or {}).get("event"),
                      "last_rejection_counters":{k:v for k,v in rej.most_common(40)}})
            # convert ns (note: file mixes us/ms scalings in some fields; report raw)
            rejection_by_file[rp]=dict(rej)
            for k,v in rej.items(): rejection_agg[k]+=v
        else:
            d=json.load(open(p,encoding="utf-8",errors="replace"))
            if "pools" in d and isinstance(d.get("pools"),list):  # inventory file
                s["inventory_pools"]=len(d["pools"]); s["inventory_reserves"]=len(d.get("reserves") or [])
                for pool in d["pools"]:
                    pair=pairkey(pool.get("mint_x",""),pool.get("mint_y",""))
                    reg_pool(pool.get("key"),pool.get("dex"),pair,rp)
                    pair_poolcount[pair]+=1; dex_pair[(pool.get("dex"),pair)]+=1
                    s.setdefault("inventory_pool_keys",[]).append(pool.get("key"))
                summaries.append(s); continue
            s["discovered_pool_count"]=d.get("discovered_pool_count")
            s["discovered_by_dex"]=d.get("discovered_pool_counts_by_dex") or d.get("pool_counts")
            s["monitored_pool_count"]=d.get("monitored_pool_count")
            s["candidate_route_count_field"]=d.get("candidate_route_count")
            s["candidate_routes_len"]=len(d.get("candidate_routes") or [])
            s["exact_evaluated_route_count"]=d.get("exact_evaluated_route_count")
            s["exact_quote_evaluations_len"]=len(d.get("exact_quote_evaluations") or [])
            s["fully_costed_candidate_count"]=d.get("fully_costed_candidate_count")
            s["positive_candidate_count"]=d.get("positive_candidate_count")
            s["positive_route_measurements_len"]=len(d.get("positive_route_measurements") or [])
            s["positive_candidate_measurements_len"]=len(d.get("positive_candidate_measurements") or [])
            s["final_unique_route_status_counts"]=d.get("final_unique_route_status_counts")
            s["final_unique_route_rejection_reason_counts"]=d.get("final_unique_route_rejection_reason_counts")
            s["discovery_funnel"]=d.get("discovery_funnel")
            s["inventory_coverage"]=d.get("inventory_coverage")
            s["mint_pairs_with_multiple_pools"]=d.get("mint_pairs_with_multiple_pools")
            s["max_route_hops"]=d.get("max_route_hops"); s["cluster"]=d.get("cluster")
            # timestamps/slots if present
            for k in list(d.keys()):
                if any(t in k.lower() for t in ["timestamp","slot","elapsed","watch_seconds","scanner_elapsed"]):
                    v=d[k]
                    if isinstance(v,(int,float,str)): s[k]=v
            # rejection details
            rj=d.get("final_unique_route_rejection_reason_counts") or {}
            rejection_by_file[rp]=dict(rj)
            for k,v in rj.items(): rejection_agg[k]+=v
            # positive measurements -> candidates
            for srcfield in ["positive_route_measurements","positive_candidate_measurements"]:
                for m in (d.get(srcfield) or []):
                    if not isinstance(m,dict): continue
                    row={"file":rp,"source_field":srcfield}
                    for k,v in m.items():
                        if isinstance(v,list) and v and isinstance(v[0],int) and len(v)==32: row[k]=b58(v)
                        elif isinstance(v,(str,int,float,bool)) or v is None: row[k]=v
                        elif isinstance(v,list): row[k]=str(v)[:300]
                        else: row[k]=str(v)[:300]
                    positive.append(row)
            # candidate routes -> pools/pairs/dexes
            dexes=collections.Counter(); hops=collections.Counter(); slots=[]
            uniq=set()
            for r in (d.get("candidate_routes") or []):
                if not isinstance(r,dict): continue
                hops[r.get("route_hop_count")]+=1
                for pk,dk in [("pool_a","pool_a_dex"),("pool_b","pool_b_dex")]:
                    if r.get(pk):
                        addr=b58(r[pk]); pair=None
                        # pair from hops mints
                        hm=r.get("route_hops") or []
                        reg_pool(addr, r.get(dk), None, rp); uniq.add(addr); dexes[r.get(dk)]+=1
                for sk in ["pool_a_quote_snapshot_slot","pool_b_quote_snapshot_slot","quote_snapshot_slot","pool_a_ws_slot","pool_b_ws_slot"]:
                    if r.get(sk) is not None: slots.append(int(r[sk]))
            s["candidate_route_dex_legs"]=dict(dexes); s["candidate_route_hops"]= {str(k):v for k,v in hops.items()}
            s["candidate_unique_pools_in_routes"]=len(uniq)
            s["route_slot_min"]=min(slots) if slots else None; s["route_slot_max"]=max(slots) if slots else None
            pools_by_file[rp]={"unique_pools":sorted(uniq)}
            # exact evaluations statuses
            est=collections.Counter(str(e.get("status"))+"/"+str(e.get("reason"))[:60] for e in (d.get("exact_quote_evaluations") or []) if isinstance(e,dict))
            s["exact_eval_status_reason_top"]=dict(est.most_common(10))
            # numeric fields inside exact evaluations (profit/fees if present): collect key names + ranges
            numkeys=collections.Counter()
            for e in (d.get("exact_quote_evaluations") or []):
                if isinstance(e,dict):
                    for k,v in e.items():
                        if isinstance(v,(int,float)): numkeys[k]+=1
            s["exact_eval_numeric_keys"]=dict(numkeys.most_common(30))
    except Exception as e:
        s["error"]=str(e)[:300]
    summaries.append(s)

# ---------- 3. stderr / logs reason mining ----------
def mine_log(path, maxlines=None):
    c=collections.Counter(); pools=set(); examples={}
    p=os.path.join(ROOT,path)
    if not os.path.exists(p): return {},[],{}
    txt=open(p,encoding="utf-8",errors="replace").read()
    for pat,name in [(r"quarantined dead pool.*?code=(\S+)","quarantine_code"),
                     (r"insufficient_bin_array_coverage","insufficient_bin_array_coverage"),
                     (r"all providers cooling down","all_providers_cooling_down"),
                     (r"no HTTP provider produced a fresh coherent","no_fresh_coherent_snapshot"),
                     (r"quote_rejected","quote_rejected_token"),
                     (r"pool_snapshot_drift","pool_snapshot_drift"),
                     (r"timed out waiting for accountSubscribe","ws_subscribe_timeout"),
                     (r"no_positive_size_after_modeled_costs|no evaluated loan size has positive profit","no_positive_after_costs"),
                     (r"stale","stale_token")]:
        c[name]=len(re.findall(pat,txt))
    for m in re.finditer(r"quarantined dead pool for 600s: pool=(\S+) code=(\S+)",txt): pools.add(m.group(1))
    for m in re.finditer(r"(Spot pre-screener:.*|Route candidates:.*|Inventory file:.*|route pool universe:.*|Kamino flash-loanable.*|WebSocket coverage degraded:.*|watch cutoff:.*)",txt):
        examples.setdefault("key_lines",[]).append(m.group(1)[:400])
    return dict(c),sorted(pools),examples

log_mining={}
for lp in ["artifacts/shadow-2hop-targeted-20261229.stderr.log","artifacts/mainnet-shadow-postfix-20261227.log",
           "artifacts/local-shadow-watch-full-20261223.json"]:
    if lp.endswith(".log"):
        c,pools,ex=mine_log(lp); log_mining[lp]={"counts":c,"quarantined_pools":pools,"key_lines":ex.get("key_lines",[])[:12]}

# cross-file pool union (enumerated pools only: candidate_routes + inventory + quarantine)
cross_dex_pairs=collections.Counter()
for addr,e in all_pools.items():
    if len(e["dexes"])>1: cross_dex_pairs[addr]=len(e["dexes"])
multi_file_pools=sum(1 for e in all_pools.values() if len(e["files"])>1)

out={"generated_from":"analyze_offline.py (offline, existing files only)",
     "normalization":"WSOL So111...12 canonical SOL/WSOL; pair key sorted mints",
     "dataset_inventory_count":len(inventory),
     "summaries":summaries,
     "positive_measurements":positive,
     "rejection_agg":dict(rejection_agg.most_common(80)),
     "rejection_by_file":rejection_by_file,
     "enumerated_pool_union":{"count":len(all_pools),
        "multi_dex_address_count":len(cross_dex_pairs),
        "pools_in_multiple_files":multi_file_pools,
        "by_dex_legs":{d:sum(1 for e in all_pools.values() if d in e["dexes"]) for d in sorted({x for e in all_pools.values() for x in e["dexes"]})},
        "sample_pools":[{"pool":a,"dexes":sorted(e["dexes"]),"files":sorted(e["files"])} for a,e in list(all_pools.items())[:20]]},
     "inventory_file_pair_counts":{f"{label(p.split('|')[0])}|{label(p.split('|')[1])}":c for p,c in pair_poolcount.most_common(20)},
     "log_mining":log_mining}
with open(os.path.join(OUT,"summary.json"),"w",encoding="utf-8") as f: json.dump(out,f,indent=1,ensure_ascii=False,default=str)
with open(os.path.join(OUT,"positive_measurements.json"),"w",encoding="utf-8") as f: json.dump(positive,f,indent=1,ensure_ascii=False,default=str)
with open(os.path.join(OUT,"rejection_counts.csv"),"w",newline="",encoding="utf-8") as f:
    w=csv.writer(f); w.writerow(["file","reason_or_counter","count"])
    for fn,d in rejection_by_file.items():
        for k,v in sorted(d.items(),key=lambda x:-x[1] if isinstance(x[1],(int,float)) else 0): w.writerow([fn,k,v])
print(json.dumps({"inventory_files":len(inventory),"summaries":len(summaries),"positive_rows":len(positive),
 "enumerated_pools_union":len(all_pools),"rejection_agg_top":dict(rejection_agg.most_common(10))},indent=1))
for s in summaries: print(s.get("file"),"| disc=",s.get("discovered_pool_count"),"| cand=",s.get("candidate_routes_len"),"| exact_eval=",s.get("exact_evaluated_route_count"),"| positive=",s.get("positive_candidate_count"),"| fully_costed=",s.get("fully_costed_candidate_count"),"| events=",s.get("events"))
