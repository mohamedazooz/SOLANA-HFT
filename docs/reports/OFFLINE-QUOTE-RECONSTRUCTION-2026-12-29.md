# Offline Quote Reconstruction — Phase 2 (2026-12-29)

> Continues `docs/reports/MARKET-INTELLIGENCE-2026-12-29.md`. Offline only: no RPC, no WebSocket,
> no discovery/downloads, no signing, no config/threshold changes, no edits to existing files.
> Reproduce: `python artifacts/offline-quote-reconstruction-20261229/phase2_reconstruct.py`.
> Outputs: `canonical_pool_inventory.csv`, `reconstructed_pool_states.csv`, `replayable_routes.csv`,
> `offline_exact_quotes.csv`, `opportunity_rankings.csv`, `missing_account_matrix.csv`,
> `inventory_reconciliation.json`, `offline_replay_summary.json`, `pair_efficiency.csv`.
> DLMM/Raydium interpretation per `docs/knowledge/protocols/meteora-dlmm/README.md` and
> `docs/knowledge/protocols/raydium/README.md` (read first). Stable route identity used everywhere:
> `borrow_mint | ordered pool addresses | ordered mints | ordered DEXes | hop_count` (+ sha256 prefix).

## Bottom line

**0 of the 9,305-pool universe is exact-quoteable from local data.** No raw account bytes (pool,
bin-array, tick-array, vault, reserve, observation) exist in any local artifact, so no DEX adapter
can be invoked offline against reconstructed state. The strongest mainnet route ever recorded is
**−8 bps after all modeled costs**. The only positive-net rows anywhere are **devnet** fixtures
requiring simulation. Nothing was promoted to Verified.

## 1. Inventory reconciliation (canonical pools = 13,275)

| Source | Enumerated pools | Notes |
|---|---|---|
| `data/discovery-inventory.json` | 10,655 | DLMM 4,999; DAMM‑V2 3,000; `Raydium` 2,656 (generic label = CLMM 2,000 + CPMM 656 per scanner reports) |
| 9,305 universe (2026‑12‑29 run) | aggregate only | = 10,655 − 1,350 `hygiene_mint_rejected` dormant (DLMM 242, DAMM‑V2 54, CLMM 993, CPMM 61) → 4,757/2,946/1,007/595, **exact per-DEX match**; identities of the excluded 1,350 are not retained anywhere |
| `%TEMP%\solana-hft-multi-dex-inventory.json` | 351 | Separate selection (CLMM 146, DLMM 110, AMMv4 70, CPMM 14, DAMM‑V1 5, DLMM‑Pro 3, DAMM‑V2 3); 286 pairs |
| Other `data/**` inventories (legacy 6,629; top100; majors 348; deep-usd 412; lowfee/midcap/highvol subsets; non-damm 1,400/94; liquid 87…) | subsets/overlaps | All enumerated, deduplicated by pool address |
| Candidate-route pools in 39 reports | + devnet pools | Added with `sources=candidate_routes:…` |

Canonical union: **13,275 pools, 11,272 pairs, 516 cross-DEX pairs** (`canonical_pool_inventory.csv`;
per-pool: original mint_x/y orientation, sorted pair, DEX labels as recorded incl. the generic
`Raydium`, fee_bps/bin_step/program_id where recorded, all source files + timestamps, in‑10655 flag).
No addresses were invented for aggregate-only records. DEX label caveat: `Raydium` pools in
`discovery-inventory.json` cannot be split CLMM/CPMM from that file's `dex` field alone.

## 2. Historical state reconstruction

Recovered per pool (`reconstructed_pool_states.csv`, `missing_account_matrix.csv`):
liquidity_rank_raw for 791 pools; both-mint decimals for 451 pools (only mints appearing in exact
evaluations); quote/WS slots, flash-fee sf and reserve-available where evaluations reference the pool;
fee_bps only where an inventory recorded it. **Missing for every pool:** raw pool account bytes,
DLMM bin-array bytes, CLMM tick-array + observation bytes, vault/reserve bytes, DAMM/CPMM config bytes.
Search proof: across `data/**/*.json`, `artifacts/*.json`, `logs/*.json` the only account-like keys are
`ws_account_update_counts[].account` (32-byte addresses) and `ws_*_notifications` counters (0).
Snapshots were never merged across slots in this analysis; each economics row keeps its own `quote_slot`.

## 3. Exact-quote replay feasibility: NOT POSSIBLE locally

Adapters are pure functions of decoded account state — e.g. DLMM builds `HashMap<Pubkey, BinArray>`
from account bytes (`crates/arb-meteora-dlmm/src/lib.rs`, bin_arrays ~1124–1185) and rejects empty
bin sets (~1407, ~1742); Raydium CLMM requires `ClmmPoolState` + tick arrays + a program-owned
observation account bound to the pool (`docs/knowledge/protocols/raydium/README.md`); DAMM‑v2/CPMM
require pool+vault bytes. Since **zero** such bytes exist locally, `replayable_routes.csv` and
`offline_exact_quotes.csv` are intentionally empty (header + reason row). Building a harness whose
inputs don't exist would require RPC downloads — forbidden by this phase. No approximate math was
labeled exact; no Rust code was changed (dirty tree preserved), so no cargo tests were run.

## 4. Route identity reconstruction

Historical JSON reports: **3,701 route instances, 1,016 distinct stable route keys** across 39 reports
(`opportunity_rankings.csv` carries the key per economics row). The 2026‑12‑29 JSONL's 2,500
`route_reevaluated` events remain **unreconstructable**: they carry `route_index` + slot only.
Why (code evidence, read-only): the emitter `route_event_value` (`apps/bot/src/scanner/scan_multi/evaluation.rs:2270`),
called from `log_route_event` at `apps/bot/src/scanner/scan_multi/run/entry.rs:2590`, whitelists fields
from the evaluation `Value`. The current dirty-tree source already whitelists `loan_mint`, `flash_reserve`,
`intermediate_mint`, `route_dexes`, `route_hops` (evaluation.rs:2286–2293) — but the Dec‑29 file contains
**zero** occurrences of `route_hops`, i.e. the release binary that produced it predates the working-tree
whitelist (evaluation.rs has 318 changed lines uncommitted). Even the current whitelist has **no explicit
`pool_a`/`pool_b` fields**. Recommended smallest patch when the tree is clean (not applied here):
add `"pool_a"/"pool_b"/"pool_c"`, `"pool_a_dex"…`, `"hop_count"` from the candidate at the
`entry.rs:2590` callsite into `route_event_value`, keeping the `route_key` above in every event.

## 5–6. Economics and opportunity categories (390 exact-economics rows)

**A. Verified (reconstructed exact + complete costs): 0.**
**B. Historical: 19 rows** = 14 costs-incomplete rows in `data/measurements/mainnet-scan-v2-2026-12-22.json`
(slots 484,543,566–484,544,044; note data-quality anomaly: after-cost edges of −35,073,545 bps are not
credible as economics and are flagged, not ranked on) + 5 devnet rows below.
**C. Potential: 12,485 canonical pools never referenced by any exact evaluation** (incl. all 9,305-universe
pools beyond the 77 exact-quoted Dec‑29 routes), plus 1,772 awaiting rows from Phase 1.
**D. Rejected (proven unprofitable with complete costs): 371 rows.**

Best mainnet route ever recorded (Category D): Raydium‑CLMM `3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv`
→ Meteora‑DLMM `5rCf1DM8LjKTw4YqhnoLcngyZYeNnQqztScTogYHAS6`, borrow mint SOL/WSOL, best loan
2,670,779,015 lamports (2.67 SOL), legB out 2,668,689,601, gross −2,116,122 (−7 bps), flash fee 26,708,
base 5,000 + priority 25,000 + Jito 0, **net −2,146,122 lamports (−8 bps)**, impact 0 bps,
`logs/scan-highvol-3min-20261228.json`, slot 486,804,883. Sibling rows to `HTvjzsfX…` DLMM are identical edge.

Devnet positives (Category B, **not mainnet, not verified**; `data/devnet-inventory.json`, cluster=devnet,
status `positive_candidate_requires_simulation`, slots 530,090,788–530,091,077; `best_loan_raw` empty and
leg outputs implausible — treat as fixture data): CLMM `TWsAV8F…`→CLMM `GznJAQ8…` net +36,936,017;
CLMM `TWsAV8F…`→CLMM `Crs1wC9…` +36,876,265; DLMM `BnWJAjC…`→DLMM `FKdFgMY…` +3,658,935;
DLMM `3hwSoL6…`→DLMM `5mdCFBh…` +130,988; DLMM `Er4tyRS…`→DLMM `J27V7Tk…` +11,460 (all WSOL, fees: network 5,000, priority/Jito 0).

## 7. Efficiency: where to look first (pair_efficiency.csv)

| Pair | Canonical pools | Cross-DEX | Exact-econ routes | Best gross edge | Best after-cost edge |
|---|---|---|---|---|---|
| USDC\|SOL/WSOL | 72 | yes | 170 | +35 bps (dust borrow 1,427, costs incomplete) | **−8 bps** (complete) |
| MET\|SOL/WSOL | 27 | yes | 10 | +4 bps | −39 bps |
| USDT\|SOL/WSOL (`Es9vMFrz…`) | 14 | yes | 4 | −4 bps | −19 bps |
| CARDS\|USDC | 9 | yes | 1 | +6 bps | −1,570 bps |

Priority pools: `3ucNos4N…` (CLMM SOL/USDC) and `5rCf1DM8…`/`HTvjzsfX…` (DLMM SOL/USDC) — the only
pair with complete-cost edges within 10 bps of par at multi-SOL size and 0 bps impact.
Everything else is ≥19 bps away after costs or dust-sized. Do not prioritize the 993 dormant CLMM
or AMMv4/DAMM‑V1/DLMM‑Pro TEMP pools (no adapter economics recorded for them here).

## 8. Precisely what is missing to ever replay offline
Per-pool raw bytes that were never persisted locally: DLMM `LbPair` + every traversed `BinArray`;
CLMM pool state + tick arrays + observation; DAMM‑v2/CPMM pool + vaults (+ AmmConfig); Kamino reserve
bytes (only availability/feesf scalars were kept); mint decimals for ~96% of canonical pools; and, in
JSONL events, pool identities. Minimum future fix (separate, approved task): persist the exact
`getMultipleAccounts` snapshot payloads the scanner already fetches for quoting, keyed by slot —
then this harness can replay with zero network. Until then: **reconstructable & exact-quoteable = 0 / 9,305 (0%)**,
strongest mainnet route = −8 bps (unprofitable), and no profitable mainnet opportunity exists in local data.

## Verification
Script re-run twice with identical headline counts (13,275 canonical; 390 econ rows; A=0). `git status`
at start (80 entries: 78 pre-existing + Phase‑1 outputs) vs end (only Phase‑2 new files added; no
pre-existing file modified). No cargo tests run — no code changed; inventing a network-fed harness
was explicitly out of bounds.
