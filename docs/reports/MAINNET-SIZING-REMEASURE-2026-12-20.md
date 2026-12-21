# Mainnet sizing remeasure — 2026-12-20

Cluster: `mainnet-beta`. Date: 2026-12-20. Working tree: dirty `main` at
`ac23ca3`. No pull was performed. This run is read/quote only. No transaction
was signed or submitted.

This is a sizing remeasure after the max-net-after-fees search change. It is
not evidence of profitability.

## Scope

- Read/quote: `segment_mainnet_readonly` on known SOL/USDC DLMM, CLMM, and CPMM pools.
- Bounded CU probe: `cu_probe` with `CUPROBE_MAX_CANDIDATES=8`, then 32, then 128.
- Inventory: `data/discovery-inventory.json` (6,629 pools). 163,450 two-pool candidates.
- Send: not authorized. `ENABLE_LIVE_SUBMIT=false`, `APP_MODE=shadow`, `SIGNER_BACKEND=disabled`.

`.env` still has `SOLANA_CLUSTER=devnet` and `APP_MODE=production`. Process
environment forced `mainnet-beta` / shadow / no live submit. Secrets were not
printed. `.env` contains a keyed RPC URL; rotate that key.

## RPC

Host `mainnet.helius-rpc.com` answered `getSlot` at confirmed slot `483780048`.

## Quote versus chain

`segment_mainnet_readonly` at slot `483780091`:

| Pool | Direction | quote_in | quote_out | breakpoints |
| --- | --- | --- | --- | --- |
| DLMM `GJA5EuRNESccQ86yTzBNKNz2JxMZhW6Z6xbmQyk7mLjQ` | X_TO_Y | 1,000,000 | 57,861 | 4 |
| DLMM same | Y_TO_X | 1,000,000 | 16,517,718 | 4 |
| CLMM `3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv` | X_TO_Y | 1,000,000 | 59,645 | 4 |
| CLMM same | Y_TO_X | 1,000,000 | 16,752,287 | 4 |
| CPMM `fAjTnZ9QqJkUmrr8cXutkYhpVge2qqtSZNt9qKn7YC2` | X_TO_Y | 1,000,000 | 59,497 | 0 |
| CPMM same | Y_TO_X | 1,000,000 | 16,018,059 | 0 |

CLMM→DLMM inverted one breakpoint at `492010399`. Sizing on
`[1_000_000, 500_000_000]` failed closed: marginal spread rejected the route
before profit quotes. No sized principal was produced for that route.

## CU probe

All probed candidates failed before a feasible sized plan:

- Candidates 1–8 and later WSOL loans on DAMM pair
  `8Pm2kZpnxD3hoMmt4bjStX2Pw2Z9abpbHzZxMPqxPmie` /
  `CGPxT5d1uf9a8cKVJuZaJAU76t2EfLGbTmRbfvLLZp5j`:
  `evaluated 0, infeasible 512`. First failure: leg A zero output.
  Histogram also included DAMM v2 price-range violations.
- Later USDC loans on the same pair: marginal spread rejected the route
  before sizing (`evaluated 0, infeasible 0`).

The 8 / 32 / 128 walks never left that one pool pair. Probe order currently
groups many reserve/mint variants of the first DAMM pair. This is not a full
walk of the 163,450 candidates.

`transaction_submitted` was `false` on every summary.

## What this remeasure does and does not show

- Live quotes and breakpoint inversion still work on the known SOL/USDC pools.
- The new search evaluated up to the adaptive budget of 512 sizes on the
  infeasible DAMM pair, instead of stopping at a handful of depth breakpoints.
- No live route in this bounded walk produced a positive net after fees.
- No simulation CU number was recorded because no candidate reached a feasible plan.
- No send, landing, or confirmation was attempted.

Logs:

- `docs/reports/_mainnet-segment-readonly-sizing-2026-12-20.log`
- `docs/reports/_mainnet-cu-probe-sizing-2026-12-20.log`
- `docs/reports/_mainnet-cu-probe-sizing-32-2026-12-20.log`
- `docs/reports/_mainnet-cu-probe-sizing-128-2026-12-20.log`
