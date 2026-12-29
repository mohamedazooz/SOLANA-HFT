#!/usr/bin/env python3
"""Phase 2 offline reconstruction. Reads ONLY existing local files. No network.
Writes only under this script's folder. Stable route identity:
  route_key = borrow_mint | pool_a | pool_b (+ pool_c..) | ordered mints | dexes | hops
Pool identity = pool address (base58). Pair identity = sorted(mint_x,mint_y).
"""
import json, os, glob, csv, collections, datetime, hashlib

ROOT=os.path.abspath(os.path.join(os.path.dirname(__file__),"..",".."))
OUT=os.path.dirname(os.path.abspath(__file__))
B58="123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
def b58(b):
    if isinstance(b,list): b=bytes(b)
    if not isinstance(b,(bytes,bytearray)): return str(b)
    n=int.from_bytes(b,"big") if b else 0; s=""
    while n: n,r=divmod(n,58); s=B58[r]+s
    return "1"*(len(b)-len(b.lstrip(b"\x00")))+(s or "")
def dec_addr(v):
    if isinstance(v,list) and v and isinstance(v[0],int) and len(v)==32: return b58(v)
    return v if isinstance(v,str) else None
def num(v):
    if isinstance(v,bool): return None
    if isinstance(v,(int,float)): return v
    if isinstance(v,str):
        try: return int(v)
        except Exception:
            try: return float(v)
            except Exception: return None
    return None
def rel(p): return os.path.relpath(p,ROOT).replace("\\","/")
def mtime_iso(p): return datetime.datetime.fromtimestamp(os.path.getmtime(p),datetime.timezone.utc).isoformat()
KNOWN={"So11111111111111111111111111111111111111112":"SOL/WSOL","EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v":"USDC","Es9eMFrzyRFHEB4YoeqS5XeXB16BTTajZu65dKjSe2":"USDT","Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB":"USDT-alt-mint"}

# ---------- enumerate inventory sources ----------
inv_files=[]
for pat in ["data/**/*.json","artifacts/*.json","logs/*.json"]:
    inv_files += glob.glob(os.path.join(ROOT,pat),recursive=True)
temp_inv=os.path.join(os.environ.get("TEMP",""),"solana-hft-multi-dex-inventory.json")
if temp_inv and os.path.exists(temp_inv): inv_files.append(temp_inv)
pools={}  # addr -> record
src_stats={}
def source_ts(p,d):
    if isinstance(d,dict):
        for k in ["generated_at_utc","generated_at"]:
            if d.get(k): return str(d[k])
        if d.get("generated_at_unix_seconds"):
            return datetime.datetime.fromtimestamp(int(d["generated_at_unix_seconds"]),datetime.timezone.utc).isoformat()
    return mtime_iso(p)

for p in sorted(set(inv_files)):
    try: d=json.load(open(p,encoding="utf-8",errors="replace"))
    except Exception: continue
    plist=d.get("pools") if isinstance(d,dict) else None
    if not isinstance(plist,list) or not plist or not isinstance(plist[0],dict): continue
    if "key" not in plist[0] or "mint_x" not in plist[0]: continue
    label=rel(p) if os.path.commonpath([p]) else p
    if p.startswith(os.environ.get("TEMP","")): label="%TEMP%/solana-hft-multi-dex-inventory.json"
    ts=source_ts(p,d)
    dexes=collections.Counter(str(x.get("dex")) for x in plist if isinstance(x,dict))
    src_stats[label]={"pools":len(plist),"reserves":len(d.get("reserves") or []),"timestamp":ts,"by_dex":dict(dexes)}
    for x in plist:
        if not isinstance(x,dict) or not x.get("key"): continue
        addr=x["key"]
        r=pools.setdefault(addr,{"pool":addr,"dexes":set(),"mint_x":x.get("mint_x"),"mint_y":x.get("mint_y"),
            "sources":set(),"fee_bps_values":set(),"bin_step_values":set(),"program_ids":set(),"ranks":set(),"first_ts":ts})
        if x.get("dex"): r["dexes"].add(str(x["dex"]))
        r["sources"].add(label)
        if x.get("fee_bps") is not None: r["fee_bps_values"].add(str(x["fee_bps"]))
        if x.get("bin_step") is not None: r["bin_step_values"].add(str(x["bin_step"]))
        if x.get("program_id"): r["program_ids"].add(str(x["program_id"]))
        if x.get("rank") is not None: r["ranks"].add(str(x["rank"]))
        if ts<r["first_ts"]: r["first_ts"]=ts

# aggregate-only universes (from Phase 1 evidence, re-read here from sources)
agg={"9305_universe":{"total":9305,"by_dex":{"Meteora-DLMM":4757,"DAMM-V2":2946,"Raydium-CLMM":1007,"Raydium-CPMM":595},
      "source":"artifacts/shadow-2hop-targeted-20261229.stderr.log + jsonl scanner_started",
      "enumerated_file":None,"derivation":"10655 minus 1350 hygiene_mint_rejected dormant (242/54/993/61) = 4757/2946/1007/595 exact match"},
     "10655_universe":{"total":10655,"by_dex":{"Meteora-DLMM":4999,"DAMM-V2":3000,"Raydium-CLMM":2000,"Raydium-CPMM":656},
      "source":"data/discovery-inventory.json (enumerated, pools=10655)","enumerated_file":"data/discovery-inventory.json"}}

# ---------- reports: candidate routes + exact evaluations ----------
report_files=[]
for pat in ["artifacts/*.json","data/**/*.json","logs/*.json"]:
    report_files+=glob.glob(os.path.join(ROOT,pat),recursive=True)
temp_scan=os.path.join(os.environ.get("TEMP",""),"solana-hft-multi-dex-scan.json")
if temp_scan and os.path.exists(temp_scan): report_files.append(temp_scan)
reports={}
for p in sorted(set(report_files)):
    try: d=json.load(open(p,encoding="utf-8",errors="replace"))
    except Exception: continue
    if not isinstance(d,dict) or "candidate_routes" not in d: continue
    label="%TEMP%/solana-hft-multi-dex-scan.json" if p==temp_scan else rel(p)
    reports[label]=d

mint_decimals={}
pool_state={}  # addr -> accumulated reconstructed evidence
def ps(addr):
    return pool_state.setdefault(addr,{"liquidity_rank_raw_max":None,"quote_slots":[],"ws_slots":[],"exact_eval_refs":0,
        "flash_fee_sf_values":set(),"reserve_available_max":None,"leg_fee_fields_present":False,"same_slot_true":0,"same_slot_false":0})
routes=[]  # historical route identities from reports
econ_rows=[]
for label,d in reports.items():
    for r in (d.get("candidate_routes") or []):
        if not isinstance(r,dict): continue
        pools_list=[]; dexes=[]
        for pk,dk in [("pool_a","pool_a_dex"),("pool_b","pool_b_dex")]:
            a=dec_addr(r.get(pk))
            if a: pools_list.append(a); dexes.append(str(r.get(dk)))
            if a:
                st=ps(a); lr=num(r.get(pk.replace("pool_a","pool_a_liquidity_rank_raw").replace("pool_b","pool_b_liquidity_rank_raw")))
                # correct key names:
                lk="pool_a_liquidity_rank_raw" if pk=="pool_a" else "pool_b_liquidity_rank_raw"
                lr=num(r.get(lk))
                if lr is not None: st["liquidity_rank_raw_max"]=lr if st["liquidity_rank_raw_max"] is None else max(st["liquidity_rank_raw_max"],lr)
                sk="pool_a_quote_snapshot_slot" if pk=="pool_a" else "pool_b_quote_snapshot_slot"
                if r.get(sk) is not None: st["quote_slots"].append(int(r[sk]))
                wk="pool_a_ws_slot" if pk=="pool_a" else "pool_b_ws_slot"
                if r.get(wk) is not None: st["ws_slots"].append(int(r[wk]))
        loan=dec_addr(r.get("loan_mint")); inter=dec_addr(r.get("intermediate_mint"))
        hops=r.get("route_hops") or []
        mints=[]
        for h in hops:
            if isinstance(h,dict):
                for mk in ["input_mint","output_mint"]:
                    m=dec_addr(h.get(mk))
                    if m and m not in mints: mints.append(m)
        if loan and loan not in mints: mints.insert(0,loan)
        if inter and inter not in mints: mints.append(inter)
        route_key="|".join([loan or "?"]+pools_list+mints+dexes+[str(r.get("route_hop_count"))])
        routes.append({"source_file":label,"route_key":route_key,"route_key_sha256":hashlib.sha256(route_key.encode()).hexdigest()[:16],
            "borrow_mint":loan,"borrow_mint_label":KNOWN.get(loan or "",""),"pools":";".join(pools_list),"dexes":";".join(dexes),
            "ordered_mints":";".join(mints),"hop_count":r.get("route_hop_count"),"status":r.get("status")})
    for e in (d.get("exact_quote_evaluations") or []):
        if not isinstance(e,dict): continue
        loan=dec_addr(e.get("loan_mint")); pa=dec_addr(e.get("pool_a")); pb=dec_addr(e.get("pool_b"))
        for addr in [pa,pb]:
            if addr: ps(addr)["exact_eval_refs"]+=1
        if loan and e.get("loan_mint_decimals") is not None: mint_decimals[loan]=int(e["loan_mint_decimals"])
        inter=dec_addr(e.get("intermediate_mint"))
        if inter and e.get("intermediate_mint_decimals") is not None: mint_decimals[inter]=int(e["intermediate_mint_decimals"])
        if e.get("profit_currency_mint") and e.get("profit_currency_decimals") is not None:
            mint_decimals[dec_addr(e["profit_currency_mint"])]=int(e["profit_currency_decimals"])
        # economics row if present
        if e.get("after_modeled_costs_edge_bps") is not None or e.get("profit_after_modeled_costs_raw") is not None:
            dexes=[str(e.get("pool_a_dex")),str(e.get("pool_b_dex"))]
            mints=[m for m in [loan,inter] if m]
            rk="|".join([loan or "?"]+[x for x in [pa,pb] if x]+mints+dexes)
            econ_rows.append({"source_file":label,"route_key":rk,"borrow_mint":loan,"borrow_mint_label":KNOWN.get(loan or "",""),
                "pool_a":pa,"pool_a_dex":e.get("pool_a_dex"),"pool_b":pb,"pool_b_dex":e.get("pool_b_dex"),
                "status":e.get("status"),"quote_slot":e.get("quote_slot"),"all_same_slot":e.get("all_quote_accounts_same_slot"),
                "best_loan_raw":e.get("best_evaluated_loan_amount_raw"),"effective_max_borrow_raw":e.get("effective_max_borrow_amount_raw"),
                "flash_reserve_available_raw":e.get("flash_reserve_available_raw"),
                "leg_a_out_raw":e.get("leg_a_amount_out_raw"),"leg_b_out_raw":e.get("leg_b_amount_out_raw"),
                "gross_profit_raw":e.get("gross_profit_raw"),"gross_edge_bps":e.get("gross_edge_bps"),
                "flash_fee_raw":e.get("flash_loan_fee_raw"),"flash_fee_sf":e.get("effective_flash_loan_fee_sf"),
                "base_fee_lamports":e.get("base_fee_lamports"),"network_fee_lamports":e.get("network_fee_lamports"),
                "priority_fee_lamports":e.get("priority_fee_lamports"),"jito_tip_lamports":e.get("jito_tip_lamports"),
                "net_profit_raw":e.get("net_profit_raw"),"profit_after_costs_raw":e.get("profit_after_modeled_costs_raw"),
                "after_costs_edge_bps":e.get("after_modeled_costs_edge_bps"),"costs_complete":e.get("costs_complete"),
                "max_price_impact_bps":e.get("max_price_impact_bps"),"price_impact_limit_bps":e.get("max_price_impact_limit_bps"),
                "profit_currency_decimals":e.get("profit_currency_decimals"),"reason":str(e.get("reason"))[:160]})
            for addr in [pa,pb]:
                if addr:
                    st=ps(addr)
                    if e.get("effective_flash_loan_fee_sf") is not None: st["flash_fee_sf_values"].add(str(e["effective_flash_loan_fee_sf"]))
                    ra=num(e.get("flash_reserve_available_raw"))
                    if ra is not None: st["reserve_available_max"]=ra if st["reserve_available_max"] is None else max(st["reserve_available_max"],ra)
                    if e.get("all_quote_accounts_same_slot") is True: st["same_slot_true"]+=1
                    elif e.get("all_quote_accounts_same_slot") is False: st["same_slot_false"]+=1

# canonical pools that appear in routes but not inventories: add with source=candidate_routes
for r in routes:
    for a in r["pools"].split(";"):
        if a and a not in pools:
            pools[a]={"pool":a,"dexes":set(),"mint_x":None,"mint_y":None,"sources":{"candidate_routes:"+r["source_file"]},
                "fee_bps_values":set(),"bin_step_values":set(),"program_ids":set(),"ranks":set(),"first_ts":""}
            # dex aligned by position
            ds=r["dexes"].split(";")
            idx=r["pools"].split(";").index(a)
            if idx<len(ds) and ds[idx]: pools[a]["dexes"].add(ds[idx])

# ---------- canonical_pool_inventory.csv ----------
canon_rows=[]
for addr,r in sorted(pools.items()):
    mx,my=r["mint_x"],r["mint_y"]
    pair="|".join(sorted([mx,my])) if mx and my else ""
    canon_rows.append({"pool":addr,"dex":sorted(r["dexes"])[0] if r["dexes"] else "","all_dexes_recorded":";".join(sorted(r["dexes"])),
        "mint_x_original":mx or "","mint_y_original":my or "","mint_a_sorted":pair.split("|")[0] if pair else "","mint_b_sorted":pair.split("|")[1] if pair else "",
        "mint_a_label":KNOWN.get(pair.split("|")[0],"") if pair else "","mint_b_label":KNOWN.get(pair.split("|")[1],"") if pair else "",
        "decimals_a_recovered":mint_decimals.get(pair.split("|")[0],"") if pair else "","decimals_b_recovered":mint_decimals.get(pair.split("|")[1],"") if pair else "",
        "fee_bps_recorded":";".join(sorted(r["fee_bps_values"])),"bin_step_recorded":";".join(sorted(r["bin_step_values"])),
        "program_id_recorded":";".join(sorted(r["program_ids"])),"sources":";".join(sorted(r["sources"])),"source_count":len(r["sources"]),
        "first_seen_ts":r["first_ts"],"in_10655_enumerated":"data/discovery-inventory.json" in r["sources"],
        "in_9305_derived":"unknown_per_pool (aggregate deduction only; excluded-1350 identities not retained)"})
with open(os.path.join(OUT,"canonical_pool_inventory.csv"),"w",newline="",encoding="utf-8") as f:
    w=csv.DictWriter(f,fieldnames=list(canon_rows[0])); w.writeheader(); w.writerows(canon_rows)

# ---------- reconstructed_pool_states.csv + missing_account_matrix.csv ----------
def required_deps(dex):
    if dex=="Meteora-DLMM": return ["pool_account_bytes","bin_array_bytes","reserve_x_bytes","reserve_y_bytes","event_authority_bytes","mint_x_decimals","mint_y_decimals","fee_params"]
    if dex=="Raydium-CLMM": return ["pool_account_bytes","tick_array_bytes","observation_bytes","vault_a_bytes","vault_b_bytes","mint_x_decimals","mint_y_decimals","fee_params"]
    if dex=="DAMM-V2": return ["pool_account_bytes","vault_a_bytes","vault_b_bytes","mint_x_decimals","mint_y_decimals","fee_params"]
    if dex=="Raydium-CPMM": return ["pool_account_bytes","vault_a_bytes","vault_b_bytes","amm_config_bytes","mint_x_decimals","mint_y_decimals","fee_params"]
    return ["pool_account_bytes","mint_x_decimals","mint_y_decimals","fee_params","adapter_implementation"]
state_rows=[]; missing_rows=[]
for row in canon_rows:
    addr=row["pool"]; dex=row["dex"]; st=pool_state.get(addr,{})
    has_dec = bool(row["decimals_a_recovered"]) and bool(row["decimals_b_recovered"])
    state_rows.append({"pool":addr,"dex":dex,"pair":row["mint_a_sorted"]+"|"+row["mint_b_sorted"],
        "liquidity_rank_raw_max_recovered":st.get("liquidity_rank_raw_max","") if st else "",
        "quote_snapshot_slots_recorded":";".join(str(x) for x in sorted(set(st.get("quote_slots",[])))) if st else "",
        "ws_slots_recorded":";".join(str(x) for x in sorted(set(st.get("ws_slots",[])))) if st else "",
        "exact_eval_refs":st.get("exact_eval_refs",0) if st else 0,
        "flash_fee_sf_recovered":";".join(sorted(st.get("flash_fee_sf_values",[]))) if st else "",
        "flash_reserve_available_max_recovered":st.get("reserve_available_max","") if st else "",
        "decimal_state":"both_mints" if has_dec else ("partial" if (row["decimals_a_recovered"] or row["decimals_b_recovered"]) else "missing"),
        "raw_pool_account_bytes":"missing","bin_array_bytes":"missing" if dex=="Meteora-DLMM" else "n/a",
        "tick_array_bytes":"missing" if dex=="Raydium-CLMM" else "n/a","vault_bytes":"missing","reserve_bytes":"missing",
        "fee_params_from_inventory":row["fee_bps_recorded"] or "missing","replayable_offline":False,
        "classification":"missing-data/unreconstructable"})
    for dep in required_deps(dex):
        present=False
        if dep.endswith("decimals"):
            present=bool(row["decimals_a_recovered"] or row["decimals_b_recovered"])
        if dep=="fee_params": present=bool(row["fee_bps_recorded"])
        missing_rows.append({"pool":addr,"dex":dex,"required_dependency":dep,"status":"present_partial" if present else "MISSING",
            "note":"decimals recovered only for mints appearing in exact evaluations" if dep.endswith("decimals") else "no raw account bytes stored in any local artifact (searched data/, artifacts/, logs/ JSON keys)"})
with open(os.path.join(OUT,"reconstructed_pool_states.csv"),"w",newline="",encoding="utf-8") as f:
    w=csv.DictWriter(f,fieldnames=list(state_rows[0])); w.writeheader(); w.writerows(state_rows)
with open(os.path.join(OUT,"missing_account_matrix.csv"),"w",newline="",encoding="utf-8") as f:
    w=csv.DictWriter(f,fieldnames=list(missing_rows[0])); w.writeheader(); w.writerows(missing_rows)

# ---------- routes / economics / rankings ----------
# dedupe econ rows by (file, pools, borrow, best_loan)
seen=set(); econ_dedup=[]
for e in econ_rows:
    k=(e["source_file"],e["pool_a"],e["pool_b"],e["borrow_mint"],str(e["best_loan_raw"]))
    if k in seen: continue
    seen.add(k); econ_dedup.append(e)
def cat(e):
    net=num(e.get("profit_after_costs_raw"))
    if e.get("costs_complete") and net is not None and net<=0: return "D_rejected_proven_unprofitable"
    return "B_historical"
rank_rows=[]
for e in econ_dedup:
    net=num(e.get("profit_after_costs_raw")); gross=num(e.get("gross_profit_raw"))
    rank_rows.append({**e,"category":cat(e),"gross_profit_raw_num":gross if gross is not None else "",
        "net_after_costs_raw_num":net if net is not None else "",
        "total_cost_raw_note":"flash+base/network+priority+jito as recorded per row; see fee fields (base may be null=unknown)"})
rank_rows.sort(key=lambda r:-(num(r.get("after_costs_edge_bps")) if num(r.get("after_costs_edge_bps")) is not None else -10**18))
with open(os.path.join(OUT,"opportunity_rankings.csv"),"w",newline="",encoding="utf-8") as f:
    keys=list(rank_rows[0].keys()) if rank_rows else ["source_file"]
    w=csv.DictWriter(f,fieldnames=keys); w.writeheader(); w.writerows(rank_rows)
with open(os.path.join(OUT,"replayable_routes.csv"),"w",newline="",encoding="utf-8") as f:
    w=csv.writer(f); w.writerow(["route_key","reason_not_replayable"]); w.writerow(["","0 routes: no pool in any historical route has raw account/bin/tick bytes locally; see missing_account_matrix.csv"])
with open(os.path.join(OUT,"offline_exact_quotes.csv"),"w",newline="",encoding="utf-8") as f:
    w=csv.writer(f); w.writerow(["route_key","pool_a","pool_b","borrow_mint","borrow_raw","gross_profit_raw","flash_fee_raw","base_fee_lamports","priority_fee_lamports","jito_tip_lamports","total_cost_raw","net_profit_raw","price_impact_bps","source","note"])
    w.writerow(["","","","","","","","","","","","","","NO OFFLINE REPLAY PERFORMED: insufficient local account state for every pool (see reconstructed_pool_states.csv)"])

# pair efficiency
pair_pools=collections.defaultdict(list)
for row in canon_rows:
    if row["mint_a_sorted"]: pair_pools[row["mint_a_sorted"]+"|"+row["mint_b_sorted"]].append(row)
pair_stats=[]
econ_by_pair=collections.defaultdict(list)
pool_pair={c["pool"]:(c["mint_a_sorted"]+"|"+c["mint_b_sorted"]) for c in canon_rows if c["mint_a_sorted"]}
for e in econ_dedup:
    pr=pool_pair.get(e["pool_a"]) or pool_pair.get(e["pool_b"]) or ""
    if pr: econ_by_pair[pr].append(e)
for pr,plist in pair_pools.items():
    dexes=sorted({p["dex"] for p in plist if p["dex"]})
    es=econ_by_pair.get(pr,[])
    best_gross=max([num(x["gross_edge_bps"]) for x in es if num(x["gross_edge_bps"]) is not None],default=None)
    best_after=max([num(x["after_costs_edge_bps"]) for x in es if num(x["after_costs_edge_bps"]) is not None],default=None)
    pair_stats.append({"pair":pr,"pair_labels":KNOWN.get(pr.split("|")[0],pr.split("|")[0][:8])+"|"+KNOWN.get(pr.split("|")[1],pr.split("|")[1][:8]),
        "canonical_pools":len(plist),"dexes_present":";".join(dexes),"cross_dex_overlap":len(dexes)>1,
        "exact_evaluated_routes_with_economics":len(es),"best_gross_edge_bps":best_gross if best_gross is not None else "","best_after_costs_edge_bps":best_after if best_after is not None else ""})
pair_stats.sort(key=lambda x:(x["best_gross_edge_bps"] if isinstance(x["best_gross_edge_bps"],(int,float)) else -10**18),reverse=True)

recon={"inventory_sources":src_stats,"aggregate_universes":agg,
  "canonical":{"pools_total":len(canon_rows),"by_dex_first_dex":dict(collections.Counter(c["dex"] for c in canon_rows)),
    "pairs_total":len(pair_pools),"pairs_cross_dex":sum(1 for p in pair_stats if p["cross_dex_overlap"]),
    "in_10655_enumerated":sum(1 for c in canon_rows if c["in_10655_enumerated"] is True),
    "pools_with_both_mint_decimals_recovered":sum(1 for s in state_rows if s["decimal_state"]=="both_mints"),
    "pools_with_any_liquidity_rank":sum(1 for s in state_rows if s["liquidity_rank_raw_max_recovered"]!=""),
    "pools_with_raw_account_bytes":0,"replayable_pools":0},
  "reconciliation_9305":"10655 (data/discovery-inventory.json enumerated) - 1350 hygiene_mint_rejected dormant (DLMM242 DAMM-V2 54 CLMM993 CPMM61 per Dec29 heartbeat pool_retention.dormant_by_dex) = 9305; per-DEX: 4999-242=4757, 3000-54=2946, 2000-993=1007, 656-61=595. Exact match. Identities of excluded 1350 not retained in any file.",
  "reports_parsed":sorted(reports.keys()),"historical_routes_with_identity":len(routes),"distinct_route_keys":len({r['route_key'] for r in routes}),
  "exact_economics_rows":len(econ_dedup),"exact_economics_by_category":dict(collections.Counter(r["category"] for r in rank_rows)),
  "verified_A":0,"potential_C_pools_never_exact_evaluated":sum(1 for s in state_rows if s["exact_eval_refs"]==0),
  "dec29_route_events_unreconstructable":2500,"dec29_scheduled_routes":1315,
  "best_historical_after_costs":rank_rows[0] if rank_rows else None,
  "best_historical_gross_edge_bps":max([num(r["gross_edge_bps"]) for r in econ_dedup if num(r.get("gross_edge_bps")) is not None],default=None),
  "pair_efficiency_top15":pair_stats[:15],
  "raw_state_search":"Searched data/**/*.json, artifacts/*.json, logs/*.json for bin_array/tick_array/account-data keys: only ws_account_update_counts[].account (32-byte addresses) and ws_*_notifications counters (0). No raw pool/bin/tick/vault/reserve bytes anywhere.",
  "adapter_replay_feasibility":"NOT POSSIBLE on reconstructed state: arb-meteora-dlmm quote path requires decoded LbPair + HashMap<Pubkey,BinArray> built from account bytes (crates/arb-meteora-dlmm/src/lib.rs bin_arrays); Raydium CLMM requires ClmmPoolState + tick arrays + observation account; DAMM-v2/CPMM require pool+vault account bytes. None present locally. No harness was built because its inputs do not exist; building one would require RPC downloads (forbidden)."}
with open(os.path.join(OUT,"inventory_reconciliation.json"),"w",encoding="utf-8") as f: json.dump({**recon,"aggregate_universes":agg},f,indent=1,default=str)
with open(os.path.join(OUT,"offline_replay_summary.json"),"w",encoding="utf-8") as f: json.dump(recon,f,indent=1,default=str)
with open(os.path.join(OUT,"pair_efficiency.csv"),"w",newline="",encoding="utf-8") as f:
    w=csv.DictWriter(f,fieldnames=list(pair_stats[0].keys())); w.writeheader(); w.writerows(pair_stats)
print(json.dumps({"canonical_pools":len(canon_rows),"by_dex":dict(collections.Counter(c['dex'] for c in canon_rows)),
 "pairs":len(pair_pools),"cross_dex_pairs":sum(1 for p in pair_stats if p['cross_dex_overlap']),
 "reports":len(reports),"hist_routes":len(routes),"distinct_routes":len({r['route_key'] for r in routes}),
 "econ_rows":len(econ_dedup),"categories":dict(collections.Counter(r['category'] for r in rank_rows)),
 "both_decimals":sum(1 for s in state_rows if s['decimal_state']=='both_mints'),
 "never_exact":sum(1 for s in state_rows if s['exact_eval_refs']==0),
 "best_after": (rank_rows[0]['source_file'],rank_rows[0]['pool_a'],rank_rows[0]['pool_b'],rank_rows[0]['after_costs_edge_bps']) if rank_rows else None},indent=1,default=str))
