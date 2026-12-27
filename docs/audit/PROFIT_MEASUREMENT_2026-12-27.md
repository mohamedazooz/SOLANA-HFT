# Profit Measurement — 2026-12-27 (measure only, no trading)

> **Not a live profit claim.** Nothing in this report was signed, submitted, or
> broadcast. Track A is a read-only mainnet scanner pass (`simulateTransaction`
> eligible only; no route reached simulation). Track B is an offline integer
> recomputation of repo formulas on canonical synthetic reserves. Neither track
> is evidence of achievable live profit; real pools, fees, latency, contention,
> and landing rates differ. No keys were used for signing (signer is disabled),
> and no `.rs` file was edited for this measurement.

## Method

- Read `apps/bot/scripts/scan_multi.ps1` before running anything. The script
  refuses to proceed unless `SOLANA_CLUSTER=mainnet-beta`,
  `APP_MODE=shadow|read-only`, `ENABLE_LIVE_SUBMIT=false`, and
  `SIGNER_BACKEND=disabled` (script lines 258–263), loads `.env` while skipping
  secret-looking keys (lines 218–255), and ends by launching the standalone
  `scan_multi` binary. The binary module states "This tool never submits
  transactions" (`apps/bot/src/scanner/scan_multi/mod.rs:8`); unsigned
  `simulateTransaction` runs only when `SCAN_SIMULATE=1`
  (`evaluation.rs:1246`, `simulation.rs:568ff`), and its own summary line says
  "no transaction is signed or submitted" (`run/entry.rs:3146`).
- Track B mirrors, in Python integers (`Fraction` only for the Kamino
  round-half step):
  - Kamino KLend origination fee: `fee = round_half_away(max(amount*flash_loan_fee_sf/2^60, 1))`,
    rejecting when `fee >= amount` (`crates/arb-kamino-klend/src/lib.rs:163-189`).
    Fixture rate used: `SF_ONE/2000` = 0.05% (`crates/arb-kamino-klend/tests/fixtures.rs:424`).
  - Raydium CPMM (`crates/arb-raydium/src/cpmm.rs:250-301`, creator fee off):
    `trade_fee = ceil(amount_in*2500/1e6)` (25 bps),
    `gross_out = floor(net_in*out_res/(in_res+net_in))`. Protocol/fund fees are
    splits of `trade_fee`, not an extra deduction from trader output.
  - Token-2022 transfer fee: `ceil(amount*bps/10000)` capped at `maximum_fee`
    (here uncapped), applied to the intermediate token on pool-1 exit **and**
    pool-2 entry ("double-charge"), mirroring input/output netting in
    `cpmm.rs:829-880` and `crates/arb-pump/src/lib.rs:858-903`.
  - Gross/net definitions from `crates/arb-strategy/src/analytical.rs`:
    `gross = route_output - borrow - flash_fee` (`gross_profit_at`, lines 330–338);
    Jito tip via `tip_lamports_for_gross` (lines 277–297): 30% of gross
    (`max_profit_share_bps=3000` default, `crates/arb-executor/src/tip_floor.rs:149`),
    floored to `MIN_BUNDLE_TIP_LAMPORTS=1000` (`crates/arb-tx/src/lib.rs:64`)
    when the floored candidate is non-zero, capped at 500,000 lamports in this
    model. `raw_per_lamport=(1,1)` (the repo test convention) so
    1 lamport = 1 raw unit for priority/tip conversion — see Sensitivity.
  - Optimisation: coarse scan (step 500 to 2,000,000) + exhaustive ±3,000 local
    refine on exact floored quotes (golden-section stalls on the step function
    created by per-hop flooring and the tip-minimum discontinuity; both the
    gross-optimal and net-optimal borrows are reported because of that kink).
  - EV: `EV_jito(p) = p*NET_jito` (non-landing cost 0);
    `EV_direct(p) = p*NET_direct - (1-p)*priority` (failed direct tx still
    pays the priority fee). Base signature fee (5,000 lamports) is excluded —
    noted as a limitation; it would only worsen every NET below.

## Track A — LIVE-READONLY SCANNER (attempted, bounded)

Environment (variable **names** only; no values/secrets printed):
process env had none of the RPC/safety names set. Repo `.env` contains the keys
`RPC_HTTP_URL`, `WS_URL`, `SOLANA_RPC_PRIMARY`, `SOLANA_WS_PRIMARY`,
`HELIUS_RPC_URL`, `SOLANA_RPC_URL` (all present, non-empty), and the non-secret
gate values `SOLANA_CLUSTER=mainnet-beta`, `APP_MODE=shadow`,
`ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SCAN_SIMULATE=0`,
`SCAN_WATCH_SECONDS=0`. A read-only `getHealth` RPC call returned
`{"jsonrpc":"2.0","result":"ok","id":1}`.

Invocation (one pass, shortest documented bounds): process env
`SCAN_SIMULATE=1` (explicit process env wins over `.env` in the script loader),
then
`pwsh -File apps/bot/scripts/scan_multi.ps1 -MaxPages 1 -WatchSeconds 1 -MeteoraPageSize 50 -RaydiumPageSize 50`.
Because no route became positive, every simulation entry stayed `skipped` —
zero `simulateTransaction` calls were triggered by positive routes in the
captured output. `-WatchSeconds 1` did **not** self-terminate the binary
(private drain timeout in `.env` is `SCAN_FINAL_DRAIN_TIMEOUT_SECONDS=1800`);
after the pass had produced its route events I stopped only the `scan_multi.exe`
process I had started (not other workers' cargo processes). No transaction was
signed or submitted at any point.

Verbatim output lines (tool-printed):

```text
Loaded repo .env variables: 367; sensitive/unneeded variables skipped: 25 (values redacted); cluster=mainnet-beta; mode=shadow; live_submit=false; signer=disabled.
Inventory ready: pools=172, Kamino reserves=306; pagination_complete=False
Coverage: {"cluster":"mainnet-beta","complete":false,"configured_max_pages":1,"meteora_dlmm":{"pages_scanned":1,"pages_reported":2790,"complete":false},"meteora_damm_v2":{"available":true,"pages_scanned":1,"pages_reported":3293,"complete":false},"meteora_dlmm_pro":{"available":true,"pages_scanned":1},"meteora_damm_v1":{"available":true,"pages_scanned":1},"pool_filters":{"min_tvl_usd":2000.0,"min_volume24h_usd":500.0,"max_pool_fee_bps":250},"raydium":{"all_liquidity":{"pages_scanned":1,"api_has_next_page":true,"complete":false},"all_volume24h":{"pages_scanned":1,"api_has_next_page":true,"complete":false}},"raydium_unsupported_program_pools_skipped":{},"pools_collected":172,"pools_by_dex":{"DAMM-V1":22,"DAMM-V2":16,"DLMM-Pro":9,"Meteora-DLMM":48,"Raydium-AMMv4":8,"Raydium-CLMM":69}}
Stage-0 mint hygiene: MintHygieneSummary { unique_mints_checked: 251, pools_before: 172, pools_after: 165,
{"base_currency": "loan_mint", "base_currency_mode": "multi-mint loan currency", "candidate_routes": 207, "cluster": "mainnet-beta", "evaluated_routes": 0, "event": "scanner_started", ... "pool_count": 165, "reserve_count": 306, ...}
{"best_evaluated_loan_amount_raw":99,"event":"route_reevaluated","flash_loan_fee_in_loan_mint_raw":"0","gross_profit_raw":"-2","jito_tip_lamports":0,...,"net_profit_raw":"-6","profit_currency":"loan_mint","profit_currency_decimals":8,"reason":"no_evaluated_loan_size_has_positive_profit_after_modeled_costs",...,"simulation":{"reason":"no_evaluated_loan_size_has_positive_profit_after_modeled_costs","status":"skipped"},...}
```

Counts over the captured pass (1 `scanner_started`, 11 `scanner_heartbeat`,
278 `route_reevaluated` events; heartbeat `exact_route_reevaluations`: 249,
`head_slot`: 486592171):

| outcome | count |
|---|---|
| `no_positive_size_after_modeled_costs` | 161 |
| `quote_rejected` | 73 |
| `marginal_spread_rejected` | 44 |
| positive net routes | **0** |

Best (maximum) `net_profit_raw` among the 161 sized routes was **-6** raw
(borrow 99, gross -2, decimals 8) — i.e. no positive route, optimal borrow, or
net profit exists to quote from Track A. This is a 1-page truncated inventory
(2790/3293 pages reported upstream), not full-market coverage.

## Track B — OFFLINE QUANTITATIVE

### B1. Kamino flash-fee curve (0.05% fixture rate, `SF_ONE/2000`)

Formula: `round_half_away(amount/2000)`, minimum 1, reject if `>= amount`.
SOL-equivalents use an illustrative $150/SOL with 6-decimal USDC raw
(1 SOL-equiv = 150,000,000 raw); the rate itself is price-independent.

| borrow | raw (USDC) | fee raw | note |
|---|---|---|---|
| 1 SOL-equiv | 150,000,000 | 75,000 | |
| 10 SOL-equiv | 1,500,000,000 | 750,000 | |
| 100 SOL-equiv | 15,000,000,000 | 7,500,000 | |
| 1000 SOL-equiv | 150,000,000,000 | 75,000,000 | |
| 1 raw (any mint) | 1 | — | **rejected** BorrowTooSmall (fee 1 >= principal 1) |
| 1,000,000 raw (fixture) | 1,000,000 | 500 | matches `fixtures.rs:424-428` |

### B2. Two-leg CPMM→CPMM (pool1 A→B 1,000,000/1,000,000; pool2 B→A spot = 1+skew)

`borrow*` below is the **gross-optimal** borrow (= direct-optimal; fixed
priority does not move it). NET columns use priority 50,000 raw (identity
conversion). T22 column is in intermediate-B raw and is already embedded in
`finalA` — it is shown as a memo component, not subtracted twice.

| skew | T22 | borrow* | finalA (gross out) | flash | pool fees (leg1+leg2) | T22 (B raw, memo) | priority | tip | gross (post-flash) | NET_jito | NET_direct | gross bps | EV_jito @0.9 / @0.5 | EV_direct @0.9 / @0.5 |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| +0.5% | 0% | 212 | 210 | 1 | 1+1 | 0 | 50,000 | 0 | -3 | -50,003 | -50,003 | -142 | -45,002.7 / -25,001.5 | -50,002.7 / -50,001.5 |
| +0.5% | 5% | 5 | 0 | 1 | 1+1 | 2 | 50,000 | 0 | -6 | -50,006 | -50,006 | -12,000 | -45,005.4 / -25,003.0 | -50,005.4 / -50,003.0 |
| +2% | 0% | 3,567 | 3,594 | 2 | 9+9 | 0 | 50,000 | 1,000 | 25 | -50,975 | -49,975 | 70 | -45,877.5 / -25,487.5 | -49,977.5 / -49,987.5 |
| +2% | 5% | 5 | 0 | 1 | 1+1 | 2 | 50,000 | 0 | -6 | -50,006 | -50,006 | -12,000 | -45,005.4 / -25,003.0 | -50,005.4 / -50,003.0 |
| +5% | 0% | 10,759 | 11,004 | 5 | 27+27 | 0 | 50,000 | 1,000 | 240 | -50,760 | -49,760 | 223 | -45,684.0 / -25,380.0 | -49,784.0 / -49,880.0 |
| +5% | 5% | 5 | 0 | 1 | 1+1 | 2 | 50,000 | 0 | -6 | -50,006 | -50,006 | -12,000 | -45,005.4 / -25,003.0 | -50,005.4 / -50,003.0 |

Reading of the table:

- **No scenario is net-positive.** At reserves of 1,000,000 raw, the entire
  gross edge at +5% skew is 240 raw — two orders of magnitude below the
  50,000-raw priority fee. EV is negative at both landing probabilities in
  every row, for both transports.
- +0.5% skew never achieves positive gross at any borrow (marginal product
  1.005 × 0.9975² × 0.9995 < 1). Continuous marginal break-even skew is
  ≈55 bps with T22 0%, and ≈1,142 bps (≈11.4%) with the 5% double T22 charge —
  above even the +5% scenario, which is why every T22-5% row is gross-negative
  everywhere (its "optimum" borrow of 5 is merely the least-negative point).
- Gross-positive borrow windows (T22 0%): +2% skew ≈ (301 … 6,901); +5% skew
  ≈ (201 … 22,101) raw (step-100 scan endpoints, approximate).
- **Tip-minimum artefact (repo-faithful):** maximising NET_jito alone picks
  borrows where gross ∈ [1,3] so the floored 30% candidate is 0 and the tip is
  0 (e.g. +5%: borrow 22,066, gross 3, NET_jito -49,997 — "better" than the
  gross optimum's -50,760 only by dodging the 1,000-lamport minimum tip).
  This is a real discontinuity in `tip_lamports_for_gross` (candidate 0 → tip
  0; candidate ≥1 → at least `min_tip`), reported here so nobody mistakes the
  artefact borrow for an economic optimum. The analytical solver models the
  same regimes explicitly (`tip_policy_thresholds`, analytical.rs:390–407).

### Sensitivity notes

- **Priority conversion dominates everything.** If instead the loan mint is
  6-decimal USDC and 50,000 lamports is price-converted at $150/SOL
  (1 lamport = 0.15 raw ⇒ 7,500 raw), every NET improves by exactly +42,500 —
  still negative in all six rows (best case +5%/0%: -8,260 with the min tip,
  or -7,260 direct). Even at priority = 0, the 1,000 min tip makes NET_jito
  negative at the gross optimum (+5%: 240 - 1,000 = -760); only a purely
  proportional tip with no minimum turns +2%/+5% (T22 0%) gross-positive
  (+18 / +168 raw). Base fee 5,000 lamports (excluded above) worsens all rows.
- **Reserve scale is the other axis.** The same skews on 1,000× reserves
  (1e9 raw), gross-optimal (coarse+local search): +2% → borrow 3,582,800,
  gross 25,841, tip 7,752, NET_jito **-31,911**; +5% → borrow 10,972,700,
  gross 240,341, tip 72,102, NET_jito **+118,239**. At 1e6× reserves the
  500,000 tip cap binds: +5% NET_jito +239,791,472 raw. Fixed network costs
  are only negligible on deep pools — exactly the regime Track A sampled
  (TVL ≥ $2,000 filter) without finding a positive route in its 1-page slice.

### B3. Cross-checks against repo tests

| check | repo expectation | Python mirror | result |
|---|---|---|---|
| Kamino `fee_math_is_exclusive_and_round_half_away` (`fixtures.rs:397-428`): sf=2^59 @1,000,001 → 500,001; sf=SF/2000 @1,000,000 → 500; @2 (50%) → 1; @1 → BorrowTooSmall | as listed | 500001 / 500 / 1 / rejected | **exact match**; cargo test run passed (see below) |
| CPMM `full_swap_result_protocol_share` (`cpmm.rs:1479-1498`): in 1,000,000, reserves 100,000,000/300,000,000 @1% → trade_fee 10,000, protocol 5,000, out = 990,000·300,000,000/100,990,000 | 2,940,885 | 2,940,885, trade_fee 10,000 | **exact match**; cargo test run passed |
| CPMM golden vectors (`curve_matches_official_test_vectors`, cpmm.rs:1461-1474): 10 into 4,000,000/70,000,000,000 → 174,999 | 174,999 | 174,999 | exact match (Python) |
| Analytical `two_cpmm_composition_has_closed_form_optimum` (`analytical.rs:1089-1110`): pools (1000,2000)→(2000,1200), no fees → optimum in [47,48] | 47–48 (continuous Möbius model) | continuous model: 48 (profit 4.555); per-hop **floored** exact quotes: profit-4 plateau spans borrows 32–60 | **delta explained**: repo candidate generation uses the continuous rational curve, while executed quotes floor every hop; flooring shifts/loses ≤ ~1 raw/hop and widens the optimum into a plateau. The production path re-scores the analytical seed with exact quotes, so this is expected, not a mirror bug. |

Targeted cargo tests actually run (queued briefly on the shared build lock,
`--test-threads=1`, `--locked`):
`cargo test -p arb-kamino-klend --test fixtures fee_math_is_exclusive_and_round_half_away` → **ok (1 passed)**;
`cargo test -p arb-raydium cpmm::tests::full_swap_result_protocol_share` → **ok (1 passed)**;
`cargo test -p arb-strategy analytical::tests::two_cpmm_composition_has_closed_form_optimum`
→ command completed, but that test's own result line scrolled out of the
captured tail (the visible lines show only the integration-test binaries
reporting 0 matched tests). I am therefore **not** claiming that third test's
pass line as observed; its expectation was instead reproduced arithmetically
in Python (continuous optimum 48 ∈ [47,48], table above).

## Limitations / not done

- Track A: 1-page truncated inventory, stopped manually (see above); no final
  scanner summary line was emitted before the stop. A full run
  (`-MaxPages 0`, longer watch) was deliberately not attempted.
- Track B: canonical synthetic reserves only; no DLMM/DAMM/CLMM venue, no
  dynamic fees, no slot drift, no CUE/priority auction dynamics, no base fee,
  no rent/ATA costs. EV probabilities are scenario inputs, not measured
  landing rates.
- No `.rs` edits, no commit, per instructions.
