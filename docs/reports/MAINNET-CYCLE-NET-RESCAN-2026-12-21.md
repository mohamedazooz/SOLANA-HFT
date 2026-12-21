# Mainnet cycle-net rescan after full-cycle sizing fix — 2026-12-21

Cluster: `mainnet-beta`. Branch: `fix/local-work-ci-20261220`
(HEAD `117b948 feat: integrate local scanner, strategy, protocol and docs work`).
No arbitrage transaction was signed or submitted.

## Question

After the sizing fix (loan size chosen by **full-cycle net profit**, with the
adaptive exact-quote budget applied to the multi-hop path as well), does any
two-pool route on mainnet show a positive net at its best size?

## Code under test

The fix is present in HEAD:

- `crates/arb-strategy/src/graph.rs`: `optimize_multi_hop_loan_amount_scored`
  uses `adaptive_candidate_budget(...)` when `max_candidates == 0` instead of a
  hardcoded 64-point budget, and a neighbor climb after golden-section
  refinement so the selected loan is the integer cycle peak.
- `crates/arb-strategy/src/optimizer.rs`: `adaptive_candidate_budget` is
  `pub(crate)`, bounded to `[64, 512]`.
- Regression test `two_pool_sizing_maximizes_cycle_net_not_first_swap_output`
  proves the sizer returns the exhaustive full-cycle optimum (loan `500` in the
  mock cycle) even though a larger loan produces more first-swap output.

This continuation made no code edits; it rebuilt, re-measured, and verified.

## Read-only segment probe (slot 484167786)

For `1,000,000` raw input, quote outputs were:

| Pool | X→Y | Y→X |
|------|-----|-----|
| DLMM `GJA5EuRNESccQ86yTzBNKNz2JxMZhW6Z6xbmQyk7mLjQ` | 56,472 | 16,938,685 |
| CLMM `3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv` | 57,952 | 17,241,564 |
| CPMM `fAjTnZ9QqJkUmrr8cXutkYhpVge2qqtSZNt9qKn7YC2` | 57,783 | 16,483,167 |

The CLMM→DLMM route was rejected by the marginal-spread filter before sizing
(`evaluated 0`), and the probe refused to sign. This is the expected fail-closed
result when the fee-adjusted marginal product cannot cover repayment.

## Focused SOL/USDC flash probe (post-fix)

`cu_probe` with `CUPROBE_MAX_CANDIDATES=16` on
`data/measurements/sol-usdc-two-pool-inventory.json` (147 candidates available,
16 probed), snapshot slot `484168588`:

- Best candidate: CLMM `3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv` →
  DLMM `5rCf1DM8LjKTw4YqhnoLcngyZYeNnQqztScTogYHAS6`
- Loan `4` USDC raw, repayment `5`; leg A out `51`, leg B out `2`,
  closing floor `min_out_b=872`
- `gross_profit_raw=-3`, `net_profit_raw=-292`, `execution_eligible=false`
- Sizing evaluated `511` exact quotes (adaptive budget active; 50 candidates
  skipped by budget — the search is bounded, not exhaustive over every integer)
- Simulation failed correctly on the closing DLMM swap:
  `ExceededAmountSlippageTolerance 6003`, `units_consumed=115167`,
  `transaction_submitted=false`, status `no_positive_size_after_modeled_costs`

Pre-fix, the same focused probe's best was `net=-304`. The post-fix best is
`-292`: the sizer now spends the full adaptive budget, but the cycle is still
negative before costs (`gross=-3`), so no size is profitable.

## Non-DAMM scanner rescan (post-fix)

Binary rebuilt with `cargo build -p bot --bin scan_multi --offline`, then run
read-only with `SOLANA_CLUSTER=mainnet-beta`, `APP_MODE=shadow`,
`ENABLE_LIVE_SUBMIT=false`, `SCAN_SIMULATE=0`,
`SCAN_INVENTORY_FILE=data/measurements/non-damm-two-pool-inventory.json`,
`DISCOVERY_MAX_POOLS_PER_DEX=0`, `SCAN_MAX_POOLS_PER_DEX=0`,
`SCAN_WATCH_SECONDS=180`, `SCAN_RESCAN_SECONDS=30`,
`SCAN_BASE_CURRENCY=ANY`.

Inventory: 94 pools (DLMM 50, CLMM 37, CPMM 7). The 180s watch scheduled 256
routes initially (`per_reserve_cycle_budget=32`, `limit_reached=true`);
30s inventory rescans expanded the final candidate set. Final
`scanner_measurement_summary`:

- `candidate_routes=672`, `exact_evaluated_unique_routes=672`, `unquoted_routes=0`
- Final statuses: `no_positive_size_after_modeled_costs=238`,
  `quote_rejected=434`
- `gross_positive_route_count=0`, `positive_routes=0`,
  `fully_costed_positive_routes_requiring_simulation=0`
- `simulation_enabled=false` (scanner never signs/submits; simulation runs only
  for positive candidates when `SCAN_SIMULATE=1`)
- Event-level summary (`_summarize_scan.py` over all reevaluations): quoted
  events 272, rejected 533, positive 0, best net `-292` (route 484, slot
  484169787), median `-5032`
- Best evaluated route in the JSON report: loan `2048` raw, `399` exact
  optimizer evaluations, objective "maximize exact net profit after flash,
  swap, transfer, network, priority and Jito costs within bounded candidate
  set", net `-292`

Elapsed scanner time was `834,644,473` µs (~835s) despite the 180s watch: the
finite watch stops new inventory scans and WS invalidations at the deadline,
then drains pre-cutoff dirty/in-flight/retry routes before writing the report.
That drain is why total runtime exceeded the watch window; no route was left
unquoted in the final summary.

Wallet balance was checked before and after via the public RPC endpoint:
`24,953,235` lamports at slot `484168859` and again at slot `484172801`
(delta 0). Nothing was sent.

## Verification (this continuation)

- `cargo build -p bot --bin scan_multi --offline` — finished.
- Regression test by substring filter:
  `cargo test -p arb-strategy two_pool_sizing_maximizes_cycle_net_not_first_swap_output --offline`
  — 1 passed. (An `--exact` run with the bare test name matched 0 tests because
  the full path is `graph::tests::...`; rerun by substring passed.)
- `cargo fmt --all -- --check` — passed.
- `cargo test -p arb-strategy --offline` — 161 lib tests + 42 composition
  tests passed.
- `cargo clippy -p arb-strategy --all-targets --offline -- -D warnings` — clean.
- After merging `origin/main` (commit `e35ec2f`, which also brings
  cluster-tagged inventory validation and a panic-free `U512` sqrt midpoint):
  `cargo test --offline --workspace` — all test suites passed; `cargo clippy
  --offline --workspace --all-targets -- -D warnings` — clean; `cargo fmt --all
  -- --check` — clean.

## Conclusion

No positive two-pool opportunity was found after the full-cycle sizing fix.
The closest quoted nets remain about `-292` raw units with **negative gross**
profit before modeled costs (e.g. gross `-3`), and the closing-leg profit
floor correctly reverts their simulations. The sizing fix changed how hard the
optimizer searches (511 evaluations on the focused probe, 399 on the scanner's
best route) and slightly improved the least-bad size (`-304` → `-292`), but it
cannot manufacture an edge when the round trip itself loses money.

## Not done / bounds

- Full 163,450-candidate discovery inventory walk
- Full 1,400-pool non-DAMM pair inventory walk
  (`data/measurements/non-damm-all-pairs-inventory.json`, built but not walked)
- Non-DAMM `cu_probe` 128-candidate rerun post-fix (scanner covered 672
  candidates; focused SOL/USDC probe covered 16 flash candidates)
- DAMM v2, Orca Whirlpool, and Pump.fun live opportunity search
- Any live flash-loan submit (no positive simulated candidate appeared)
- The exact-quote search is bounded by the adaptive budget, not a proof over
  every raw integer unit; `skipped_by_budget` counts are reported in the logs

## Artifacts

- `docs/reports/_mainnet-segment-readonly-cycle-net-2026-12-21.log`
- `docs/reports/_mainnet-cu-probe-cycle-net-sol-usdc-2026-12-21.log`
- `docs/reports/_mainnet-scan-cycle-net-2026-12-21.log`
- `data/measurements/mainnet-cycle-net-scan-2026-12-21.json`

Known standing risk (unchanged): `.env` holds plaintext key material and a
devnet cluster default; values were not printed here. Process env forced
mainnet/shadow for every run. Rotate those secrets if the file was ever copied.
