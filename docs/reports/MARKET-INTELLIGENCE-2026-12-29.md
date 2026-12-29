# Offline Market Intelligence — 2026-12-29

> **Scope lock:** offline analysis ONLY of data already collected locally. No pool rediscovery, no
> `getProgramAccounts`, no scanner/bot run, no RPC/WebSocket requests, no signing/submission, no
> production config/threshold/risk changes. No existing file was modified; this report and
> `artifacts/offline-market-intelligence-20261229/` are new files.
> **Reproduce:** `python artifacts/offline-market-intelligence-20261229/analyze_offline.py` then
> `python artifacts/offline-market-intelligence-20261229/extract_routes.py`. All numbers below are
> taken from those scripts' outputs (`summary.json`, `dataset_inventory.csv`, `exact_candidates.csv`,
> `jsonl20261229_summary.json`, `temp_inventory_summary.json`, `rejection_counts.csv`).
> **Normalization:** mint `So11111111111111111111111111111111111111112` is canonical SOL/WSOL (the
> wrapped/native representation used by pools); `EPjFWdd5…` = USDC, `Es9eMFrzy…` = USDT; every other
> mint is kept as its full base58 address (no symbol guessing). Pair key = sorted(mint_x, mint_y).
> **Staleness rule:** a snapshot predating 2026-12-29 00:00 local is stale for "current market"
> purposes; within a run, slot spread is reported against that run's own slots. All datasets below
> except the 2026-12-29 run are stale by this rule and are used only as historical evidence.
> **Fee rule:** only fees recorded in the data are used. Where a fee field is absent it is marked
> `unknown — missing …`. No quote was fabricated and no new quote engine was built; DEX math was not
> reimplemented (repo AGENTS.md rule 7).

## Headline findings (CONFIRMED from local files)

1. **Zero economically viable routes in any local dataset.** `positive_candidate_count = 0` and
   `fully_costed_candidate_count = 0` in every shadow report parsed (2026-12-17 ×4, 2026-12-23 ×3,
   2026-12-27 ×1); `positive_route_measurements` / `positive_candidate_measurements` are empty in all.
   On 2026-12-29, of 2,500 `route_reevaluated` events, `any_positive_after_costs = 0`.
2. **Newest usable dataset:** `artifacts/shadow-2hop-targeted-20261229.jsonl` — 3,430,787 bytes,
   2,532 lines (2,531 JSON records + 1 text header), events `2026-12-29T11:59:08.923Z` →
   `12:14:09.082Z` (header local start `13:57:37+02:00`), slots 487,386,908–487,390,177.
3. **Classification of the newest run (1,315 scheduled routes):** 149 exact-quoted events
   (77 routes in `exact_quoted` occupancy at the final heartbeat), 1 `marginal_spread_rejected`,
   2,350 `quote_rejected` events; **0 viable**. The dominant failure is snapshot/coherence, not economics.

## 1. Existing-data audit

72 dataset files inventoried (`dataset_inventory.csv`): `artifacts/**/*.json|jsonl|log` +
`docs/reports/*.log|*.md` (excluding this run's output folder). Largest/newest:

| Path | Bytes | Format / records | Timestamp (UTC) |
|---|---|---|---|
| `artifacts/shadow-2hop-targeted-20261229.jsonl` | 3,430,787 | jsonl, 2,532 lines / 2,531 JSON | 2026-12-29 11:59–12:14 |
| `artifacts/shadow-2hop-targeted-20261229.stderr.log` | 125,153 | log, 13 quarantine lines | 2026-12-29 |
| `artifacts/mainnet-shadow-postfix-20261227.json` | 1,363,492 | dict, 100 candidate_routes retained (field count 100) | file mtime 2026-12-27, slots 486,421,089–486,424,603 |
| `artifacts/dlmm-2pool-scan2-20261223.json` | 6,999,715 | dict, 200 candidate_routes retained, 1,414 exact evaluations | slots in routes: none recorded |
| `artifacts/meteora-2pool-scan-20261223.json` | 3,772,807 | dict, 200 retained, 1,478 exact evaluations | 2026-12-23 |
| `artifacts/local-shadow-watch-full-20261223.json` | 2,343,023 | dict, 200 retained, 250 exact evaluations | slots 485,157,361–485,158,016 |
| `artifacts/local-shadow-watch-smoke-20261223.json` | 10,793 | dict, 240 pools, 0 routes | 2026-12-23 |
| `artifacts/mainnet-targeted-pair-report-*-20261217.json` (×4) | 67K–683K | dict, 2 pools (1 DLMM + 1 CLMM), 50 routes in postpatch | slots ≈482,556,812–482,557,223 |
| `artifacts/mainnet-targeted-pair-inventory-20261217.json` | 32,907 | dict, `pools=2`, `reserves=299` | 2026-12-17 |
| `docs/reports/_mainnet-*.log` (2026-12-20/21) | up to 1,426,300 | logs (e.g. cu-probe 30,685 lines) | 2026-12-20/21 |
| `%TEMP%\solana-hft-multi-dex-inventory.json` (outside repo, pre-existing) | 189,930 | dict, 351 pool records, keys incl. `dex,fee_bps,mint_x,mint_y,key` | mtime 2026-12-28T16:44:58Z |

No standalone decoded bin-array/tick-array/reserve-snapshot files exist in the repo artifacts;
bin/tick state exists only implicitly inside scanner runs (quarantine/missing-account reasons below).

## 2. Market model (existing data only)

**Pool universes (aggregate counts recorded by the scanner; per-pool enumeration exists only where noted):**

| Universe | Total | By DEX | Source |
|---|---|---|---|
| Newest targeted inventory (2026-12-29, 2-hop) | 9,305 | DLMM 4,757; DAMM-V2 2,946; CLMM 1,007; CPMM 595; Pump/DAMM-V1/DLMM-Pro/AMMv4/Stable 0 | stderr `Inventory file:` line + `scanner_started.inventory_coverage` |
| Prior targeted inventory (2026-12-23/27) | 10,655 | DLMM 4,999; DAMM-V2 3,000; CLMM 2,000; CPMM 656 | `discovered_pool_counts_by_dex` in 4 reports |
| TEMP inventory file (2026-12-28) | 351 enumerated | CLMM 146; DLMM 110; AMMv4 70; CPMM 14; DAMM-V1 5; DLMM-Pro 3; DAMM-V2 3 | `temp_inventory_summary.json` |

These are **different inventories** — do not merge them. The 9,305-pool file backing the 2026-12-29
run is not the 351-pool TEMP file (overlap of TEMP keys with repo candidate-route pools = 48 of 145).

**Enumerated pools (address-level):** union across all repo `candidate_routes` = **145 pools**
(DLMM 86, CLMM 39, DAMM-V2 17, CPMM 3 legs). TEMP file: 351 pools, **286 distinct pairs**,
`pairs_with_multiple_pools` >1 for the long tail; top pairs: USDC|SOL/WSOL ×14 pools,
`Es9vMFrz…|SOL/WSOL` ×4, then several ×3 (SOL| cbbtcf3a…, USDC|Xsc9qvGR…, USDC|cbbtcf3a…, MET|SOL…).
In the 10,655-pool universe, `mint_pairs_with_multiple_pools = 785` (2026-12-27 report) — same-pair
multi-venue overlap is widespread, but per-pair pool lists for that universe are **not in the files**.

**Classification (newest run, 2026-12-29):**

| Stage | Count (evidence) |
|---|---|
| Discovered | 9,305 pools (inventory) |
| Decoded / dormant-unusable | 1,350 dormant, all `hygiene_mint_rejected` (DLMM 242, CLMM 993, CPMM 61, DAMM-V2 54) |
| Hydrated | 1,715 of 1,729 unique pools in spot pre-screener |
| Quoteable (scheduled) | 1,315 routes (of 2,064 discovered; 1,288 spot-pass, 749 reject, 27 unknown) |
| Exact-quoted | 149 events; 77 routes `exact_quoted` occupancy at final heartbeat |
| Economically viable | **0** |

Orthogonal flags: Dormant/Unusable = the 1,350 hygiene rejects + 13 quarantined DLMM pools
(`insufficient_bin_array_coverage`, §11). Missing-dependencies = 81 `required quote account missing`
events (2026-12-29) and WS coverage 0/2 shards confirmed (§10).

## 3. Exact-quote coverage

| File | Routes | Exact-quoted w/ economics | Awaiting | Quote-rejected | Marginal | No-positive-size |
|---|---|---|---|---|---|---|
| `…postfix-20261227.json` | 100 | 12 | 88 | 0 | 0 | 12 |
| `…watch-full-20261223.json` | 250 | 21–30 evaluated | 220 | 9 | 8 | 13 |
| `…meteora-2pool-scan-20261223.json` | 1,478 evals | 24 | 1,454 | 6 | 14 | 4 |
| `…dlmm-2pool-scan2-20261223.json` | 1,414 evals | 0 | 0 | 1,414 (WS state uncertain) | 0 | 0 |
| targeted-pair ×4 (2026-12-17) | 2–50 | 2 each (4 files) | — | 0 | 0 | 2 each |
| `shadow-2hop-20261229.jsonl` | 1,315 scheduled / 2,500 events | 149 events | — | 2,350 events | 1 | 149 |

Across the 8 JSON reports, `exact_candidates.csv` holds 3,298 evaluation rows:
awaiting 1,772; quote_rejected 1,429; marginal_spread_rejected 62; no_positive_size 35.
Only those 35 carry full edge/fee economics — every one has `gross_edge_bps < 0`.

Hop mix where recorded (2026-12-27, 100 routes): 2-hop 58, 3-hop 42. (2026-12-23 full: 137×2-hop, 63×3-hop
of 200 retained.) The 2026-12-29 run is 2-hop only (`max_hops=2`).

## 4. Best reconstructed candidates — classified

### Verified opportunities
**None.** No route in any local file has positive profit after modeled costs, and none was simulated
as a positive candidate (`positive_simulation_passed = 0` wherever present).

### Historical candidates (exact-quoted in the past; all unprofitable — best available evidence)

| # | Route (pool_a → pool_b) | Loan mint | Best borrow | Gross (leg out) | Flash fee | Base+priority+Jito | Net after all modeled costs | Source / slot |
|---|---|---|---|---|---|---|---|---|
| H1 | Raydium-CLMM `BCDdHonby65iduz3Ev3c9v5XjNkzyu5e56KRFHpBM4T9` → Meteora-DLMM `9cBMwfapZniHryEfwJfw3yqTUM266SzcsUDvcvkWWAPY` | USDC (6dp) | 4,895 | −96 raw; legA 4,900, legB 4,800; gross −196 bps | 1 | base unknown—missing field (None); network 5,000 + priority 25,000 lamports-equiv; Jito 0 | **−1,867 raw; −3,814 bps** | `local-shadow-watch-full-20261223.json`, slot 485,157,930 |
| H2 | Meteora-DLMM `6cDtJkcJKFEsGDhptmgvy3XtbwyRqnW3GoGcmnwVzJ7U` → Raydium-CLMM `7j4Bq7SkbKEDJ9LjoDVFLbjpDaDxQNZKs8x2CvgcZRAY` | `bSo13r4T…` (9dp) | 32,492 | −937 raw; legB 31,556; gross −288 bps | 1 | base 5,000 + priority 25,000; Jito 0 | **−23,441 raw; −7,214 bps** | `mainnet-shadow-postfix-20261227.json`, slot 486,423,470 |
| H3 | Raydium-CLMM `AS5MV3ear4NZPMWXbCsEz3AdbCaXEnq4ChdaWsvLgkcM` → Meteora-DLMM `AGbqXEi8E5cVCxAbkKcfKXPmR9VZvsE5EKJMhNz92iR9` | `USDSwr9A…` (6dp) | 1,069 | −5 raw; gross −46 bps (best gross edge in the 35) | 1 | network 5,000 + priority 25,000; Jito 0; base unknown—missing | **−1,775 raw; −16,604 bps** | `local-shadow-watch-full-20261223.json`, slot 485,157,995 |
| H4 | route_index 821 (pool IDs **absent** from event) | SOL (9dp) | 4,809 (max 9,034,131,425,543) | **+415 lamports** gross at dust size; impact 750 bps | 0 (sf=0 in data) | base 5,000 + priority 25,000; Jito 0 | **−29,585 lamports** | `shadow-2hop-targeted-20261229.jsonl`, slot 487,390,034 |

Full ranked lists: `exact_candidates.csv` (35 rows with economics, sorted by after-cost edge) and
`route_reevaluated_20261229.csv` (149 rows with net/gross). Cross-DEX price discrepancies: in the 35
fully-costed historical quotes, gross edge is always negative (best −46 bps, worst < −200 bps in top-3);
the only positive gross in any file is H4's +415 lamports on a 4,809-lamport borrow — a dust-size
artifact that fixed costs (30,000 lamports) erase. Fees in H1/H3: `base_fee_lamports` is null in the
2026-12-23 file — recorded as unknown, not estimated.

### Theoretical opportunities
None reconstructed. The 1,288 spot-screener "pass" routes (2026-12-29) were never exact-quoted
(provider failures, §10); a spot pass is not a quote and no profit figure exists for them.

### Unverifiable / unreconstructable candidates
- All 2026-12-29 `route_reevaluated` events: no pool addresses or DEX names — route identity is
  `route_index` + slot only. Pool-level reconstruction is impossible from this file alone.
- 1,414 routes in `dlmm-2pool-scan2-20261223.json`: rejected before quoting (`live account state is
  uncertain (WebSocket … disconnected)`).
- 1,772 `awaiting_exact_quote` rows across JSON reports: never evaluated in the retained files.

## 5. Why profitable opportunities were missed (2026-12-29, 2,500 events)

| Reason (verbatim prefix) | Events | Share |
|---|---|---|
| `no HTTP provider produced a fresh coherent route snapshot` (1,783 provider #4 "all configured HTTP …"; 34+12+3 same-slot coherence; 15+9+4+2 stale; 3 state-uncertain) | 1,865 | 74.6% |
| `no_evaluated_loan_size_has_positive_profit_after_modeled_costs` | 149 | 6.0% |
| `optimizer: no feasible loan amount …` | 136 | 5.4% |
| `required quote account missing from coherent snapshot: <account>` (81 events, many distinct accounts) | 81 | 3.2% |
| `marginal_spread_rejected` | 1 | 0.04% |
| Long-tail other reasons (see `jsonl20261229_summary.json` reason map) | 268 | 10.7% |

Lifecycle transitions corroborate: provider_failed 2,350; exact_quoted 149; deferred 195;
queue_expired 496; scheduler wait p95 ≈27.3 s (final heartbeat). WS: 0/2 shards confirmed,
1,761 planned accounts, subscribe timeouts ×2 in stderr log; `pool_snapshot_drift` retries ×2.
Historical echo: 2026-12-23 `dlmm-2pool-scan2` lost all 1,414 routes to WS-disconnect state
uncertainty; `fee_free_marginal_prices_do_not_cover_the_flash_loan_fee` ×62 across JSON reports.

## 6. Hydration needed

13 DLMM pools quarantined 600 s for `insufficient_bin_array_coverage`
(`shadow-2hop-targeted-20261229.stderr.log`): `9aA2xZPSTvNq5HAfwWhMPCYXystQEbHx6zyUwDKkJpdB`,
`Dn5jC2nSF4tkzcZwH44taBRrxbvUKPpgbQ2tSghSCJEm`, `6TFBdtCo8vBt73tnCo4qKgyqWgeqqRoU8AjxUM9R8fBF`,
`4WAdL3yNyTxbYkL8UgkfNKiAQrQC6hcrHZPUomkCehxE`,
`FcXwEoNGD4wLReAWCDD79iFrvi3suX7XT7qsmDpQ8SKb`, `BPawrvpBzfNBc64epJUUPpAznfEBX5Pm7LMLdSFbEuUN`,
`46TbNEAShtPu9wEhcGcQ1wNveMG7vJNZAYgJxrQWtH34`, `B8gaXBnU1SSLisCFJvDUq1eN7YfMAx8quwtvzCwntwjB`,
`6jpe4LVKZLdUmbWLUBePL9sU9vwQHEfcWBtRdFir9ntZ`, `AXXZcJCGLQ5fNDFwdqj7u4NcDumv2bSqjfv8cmvFbqSD`,
`BtiZZkoRMF5Ep4AreZqfbsWCUNAWTDgCUie4CW2N26YU`, `UMzyM4u68Rks1jKN6XNnEJuqTWHmtycQ4He9RYn66wZ`,
`2Wq4KDaAvqsmeLZWFfS76KCD9RBumg5scfijgX7nzvDm`. Plus: 81 missing-account events (distinct accounts
in `jsonl20261229_summary.json`), and 1,350 hygiene-mint-rejected dormant pools (CLMM-heavy: 993).

## 7. Best datasets for future analysis
1. `shadow-2hop-targeted-20261229.jsonl` + `.stderr.log` — newest; full fee snapshots
   (base 5,000 + priority 25,000 lamports, Jito 0/disabled in sample), lifecycle, scheduler stats.
2. `mainnet-shadow-postfix-20261227.json` — newest JSON with full per-evaluation economics (12) and
   slot-bound candidate routes (83 enumerated pools, WS slots per pool).
3. `local-shadow-watch-full-20261223.json` — widest JSON economics (21–30 evaluated, best gross −46 bps).
4. `%TEMP%\solana-hft-multi-dex-inventory.json` — only fully enumerated multi-DEX pool list in hand
   (351 pools / 286 pairs incl. AMMv4, DAMM-V1, DLMM-Pro) — but it is **not** the 9,305-pool universe.

## 8. Engineering blockers (evidence-linked)
1. **Provider coherence/quota (dominant):** 1,865/2,500 events (74.6%) failed to obtain a fresh
   coherent same-slot snapshot on 2026-12-29; PERFORMANCE-PLAN-2026-12-28 §1 (B1/B2) measured the same.
2. **WS subscription failure:** 0/2 shards confirmed 2026-12-29 (30 s ack timeouts ×2); 2026-12-23
   run lost 1,414 routes to WS disconnect. No WS-triggered refreshes all run.
3. **Missing bin-array coverage:** 13 DLMM pools quarantined; 81 missing-account events.
4. **Fixed-cost floor:** 30,000 lamports (base+priority) vs dust-size edges (best gross +415);
   Jito tip 0 because bundle disabled in the sample snapshot — any real submission path must price it.
5. **Scheduler expiry:** 496 queue-expired, wait p95 ≈27 s vs 30 s TTL — quotes stale before evaluation.
6. **Observability gap:** `route_reevaluated` events omit pool IDs/DEXes — offline reconstruction of
   the newest run's routes is impossible (route_index only).
7. **Inventory divergence:** 9,305- vs 10,655- vs 351-pool universes across runs; no per-pool list
   retained for the two large universes, so pair-level overlap analysis is aggregate-only (785 multi-pool pairs).

## 9. Ranked smallest changes toward first verified profitable arbitrage (recommendations only)
1. **Log pool_a/pool_b + DEX + loan mint in every `route_reevaluated` event** (one-line observability
   fix; unblocks all offline reconstruction). No behavior change.
2. **Fix snapshot coherence supply, not thresholds:** raise/dedicate one paid HTTP provider quota and
   reuse the bounded single-wait already added (PERFORMANCE-PLAN §2B); target provider-failure <20%.
   Measure `no HTTP provider produced a fresh coherent route snapshot` share per run.
3. **Pre-hydrate bin arrays for the 13 quarantined DLMM pools** and alert on missing-account repeats
   before scheduling their routes (skip scheduling until coverage exists — saves queue slots).
4. **Stop re-quoting dust:** require gross edge at the *minimum feasible size* to exceed fixed costs
   (30k lamports + flash fee) before full sizing — H4-style +415-lamport "positives" waste optimizer budget.
5. **Cut scheduler expiry:** prioritize by spot-pass margin so exact quotes run before the 30 s TTL;
   496 expiries is pure waste.
6. **Resolve WS:** debug the 30 s `accountSubscribe` ack timeout (0/2 shards) or run HTTP-only
   explicitly and stop counting WS routes as monitored.
7. **Unify inventory snapshots:** persist the enumerated pool list actually used each run (the 9,305)
   alongside the JSONL, so future offline work can map pairs/DEXes without TEMP-file archaeology.
8. **Decide fee-filter/inventory size consciously** (30 vs 250 bps, MaxPages) per PERFORMANCE-PLAN
   B3/B4 — coverage changes must be operator decisions, not accidental shrinkage (412→346 pools).

## 10. What was NOT done / unverifiable
- No new quotes were computed (no provably-offline pure-quote harness was invoked; inventing one was
  out of scope and against constraints). All economics above are the scanner's own recorded figures.
- Pool-level liquidity/depth for the 9,305/10,655 universes: only aggregate counts and
  `*_liquidity_rank_raw` per candidate-route leg exist in the JSON reports; no reserve/bin/tick
  snapshots are stored as files.
- Cross-DEX price discrepancies beyond recorded gross-edge bps: unreconstructable (no stored pool
  states at a common slot across venues).
- 3-hop/4-hop opportunity search beyond already-recorded evaluations: not performed — recorded
  3-hop routes are all awaiting/negative, and no data supports constructing new multi-hop quotes.
- No cargo test/build or scanner run (per constraints); verification = script re-runs only (§11).

## 11. Verification
- `python analyze_offline.py` and `python extract_routes.py` re-run; outputs regenerated identically
  in `artifacts/offline-market-intelligence-20261229/` (`run1.txt`/`run2.txt` capture the final runs).
- `git status` before/after: branch `audit/main-engineering-hardening`, 78 pre-existing dirty entries
  at start; final check confirms only new files from this task (this report + the new artifacts folder).
