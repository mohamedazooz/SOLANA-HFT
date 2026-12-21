# Mainnet DAMM unification remeasure — 2026-12-20

Cluster: `mainnet-beta`. Date: 2026-12-20. Working tree: dirty `main`.
No pull was performed. This run is read/quote/simulate only. No transaction
was signed or submitted.

This remeasure follows DAMM v2 quote impact unification. It is not evidence
of profitability.

## Scope

- Read/quote: `segment_mainnet_readonly` on known SOL/USDC DLMM, CLMM, and CPMM pools.
- Bounded CU probe: `cu_probe` with `CUPROBE_MAX_CANDIDATES=8`.
- Inventory: `data/discovery-inventory.json`.
- Send: not authorized. Process env forced `mainnet-beta`, `shadow`,
  `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`.

## RPC

Host `mainnet.helius-rpc.com` answered. Segment probe slot `483818854`.

## Quote versus chain

| Pool | Direction | quote_in | quote_out | breakpoints |
| --- | --- | --- | --- | --- |
| DLMM `GJA5EuRNESccQ86yTzBNKNz2JxMZhW6Z6xbmQyk7mLjQ` | X_TO_Y | 1,000,000 | 59,308 | 4 |
| DLMM same | Y_TO_X | 1,000,000 | 16,114,831 | 4 |
| CLMM `3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv` | X_TO_Y | 1,000,000 | 61,207 | 4 |
| CLMM same | Y_TO_X | 1,000,000 | 16,324,714 | 4 |
| CPMM `fAjTnZ9QqJkUmrr8cXutkYhpVge2qqtSZNt9qKn7YC2` | X_TO_Y | 1,000,000 | 61,019 | 0 |
| CPMM same | Y_TO_X | 1,000,000 | 15,626,688 | 0 |

CLMM→DLMM sizing on loan `1_000_000` returned net `-18688` after 8 evaluated
sizes. The probe refused to sign or send.

## CU probe

163,450 two-pool candidates were available. The first 8 candidates were the
same DAMM pair `8Pm2kZpnxD3hoMmt4bjStX2Pw2Z9abpbHzZxMPqxPmie` /
`CGPxT5d1uf9a8cKVJuZaJAU76t2EfLGbTmRbfvLLZp5j`.

Every candidate failed closed before a feasible plan:

- first failure: DAMM swap rounds to zero output at amount `2`
- later sizes: DAMM price-range violation
- `evaluated 0`, `infeasible 512`
- no `price_impact_unknown` rejection appeared

`transaction_submitted` was `false`.

## What this remeasure does and does not show

- Live DLMM/CLMM/CPMM quotes still succeed.
- DAMM quotes now reach sizing instead of failing admission for missing impact.
- The bounded walk did not produce a positive net route.
- No simulation CU number was recorded because no candidate reached a feasible plan.
- No send, landing, or confirmation was attempted.

Logs:

- `docs/reports/_mainnet-segment-readonly-damm-unify-2026-12-20.log`
- `docs/reports/_mainnet-cu-probe-damm-unify-2026-12-20.log`
