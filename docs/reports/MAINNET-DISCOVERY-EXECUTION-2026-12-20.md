# Mainnet discovery execution — 2026-12-20

Cluster: `mainnet-beta`. Date: 2026-12-20. Working tree: dirty `main` at
`ac23ca3`. No pull was performed. This run executed Part 4 step 1–2 of
[`../23-opportunity-discovery-and-execution-plan.md`](../23-opportunity-discovery-and-execution-plan.md):
read-only discovery, quote, and simulation gating. No transaction was signed
or submitted.

`.env` still has `SOLANA_CLUSTER=devnet`. Process environment forced
`mainnet-beta`, `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`,
`ENABLE_LIVE_SUBMIT=false`, and `SIGNER_BACKEND=disabled`. Secrets were not
printed. `.env` contains keyed RPC URLs; rotate those keys.

## Preflight

All six configured HTTP hosts answered `getSlot` with genesis
`5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d`.

Wallet `2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n`:

- before: `24,953,235` lamports at slot `483815266`
- after: `24,953,235` lamports at slot `483847928`

## Quote versus chain

`segment_mainnet_readonly` at slot `483815367`, host
`mainnet.helius-rpc.com`:

| Pool | Direction | quote_in | quote_out |
| --- | --- | ---: | ---: |
| DLMM `GJA5EuRNESccQ86yTzBNKNz2JxMZhW6Z6xbmQyk7mLjQ` | X_TO_Y | 1,000,000 | 59,301 |
| DLMM same | Y_TO_X | 1,000,000 | 16,105,288 |
| CLMM `3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv` | X_TO_Y | 1,000,000 | 60,964 |
| CLMM same | Y_TO_X | 1,000,000 | 16,389,856 |
| CPMM `fAjTnZ9QqJkUmrr8cXutkYhpVge2qqtSZNt9qKn7YC2` | X_TO_Y | 1,000,000 | 60,755 |
| CPMM same | Y_TO_X | 1,000,000 | 15,693,257 |

CLMM→DLMM loan `1,000,000` net `-23,183`. The probe refused to sign or send.

## Inventory attempts

1. Unbounded `scan_multi.ps1 -MaxPages 0` was stopped after Raydium standard
   page 2301. Pages 3500–4500 still returned 200 rows; page 5000 was empty.
   A full Raydium standard walk was not completed.
2. Bounded inventory `MaxPages=8` collected 9,200 pools and 306 Kamino
   reserves. Coverage was incomplete: DLMM 8/278 pages, DAMM 4/318, Raydium
   concentrated and standard 8 pages each.
3. The first bounded scan inherited process
   `DISCOVERY_MAX_POOLS_PER_DEX=8` / `SCAN_MAX_POOLS_PER_DEX=8`. It kept 32
   pools and discovered 0 routes. That run is not a universe measurement.
4. The measurement scan forced both caps to `0` and reused the 9,200-pool
   inventory.

## Discovery scan

`scan_multi` with unlimited per-DEX retention, `SCAN_WATCH_SECONDS=90`,
`MIN_NET_PROFIT_LAMPORTS=1`, `SCAN_SIMULATE=1`:

- on-chain validated pools kept: 8,103
  (DLMM 4,000, DAMM 2,000, CLMM 1,600, CPMM 503)
- Kamino flash-loanable reserves: 245, unique mints: 130
- candidate routes: 1,184; `route_candidate_limit_reached` from the
  per-reserve cycle budget
- exact evaluated unique routes: 1,184
- `discovery_funnel`:
  - `quote_rejected`: 878
  - `no_positive_size_after_modeled_costs`: 306
  - positive / simulation passed: 0
- least-bad quoted net among 321 costed quotes: `-302`
- worst quoted net: `-5,093,851`
- simulation skipped on every costed route because no size had positive net
- WebSocket: 320 accounts accepted; 9,715 keys skipped by the subscription
  budget; summary `ws_account_subscriptions_confirmed=0`
- scanner elapsed: 1,563,842,129 µs

Top unique reject reasons:

| Count | Reason |
| ---: | --- |
| 524 | coherent same-slot route snapshot failed |
| 102 | risk rejection |
| 74 | Kamino WSOL valuation failed for USDC |
| 58 | Kamino WSOL valuation failed for mint `2b1kV6DkPAnxd5ixfnxCpjxmKwqjjaYmCZfHsFu24GXo` |
| 48 | Kamino WSOL valuation failed for jupSOL |
| 45 | optimizer |

LST pairs were present in the candidate list, including mSOL/WSOL and
jupSOL routes. Those routes did not produce a positive net.

## CU probe

`cu_probe` with `CUPROBE_MAX_CANDIDATES=8` probed 8 WSOL candidates on
`CGPxT5d1uf9a8cKVJuZaJAU76t2EfLGbTmRbfvLLZp5j` /
`Ft8FD9gg1TdawhWijNzdkpYTiVL8ETfY6gAwS24bwYio`. All 8 failed before sizing:
marginal spread rejected the route. `best=null`. `transaction_submitted=false`.

## Canary submit

Not run. No route cleared repayment + modeled costs + the profit floor, so
simulation never passed. Live submit stayed off.

## Not done

- Full unbounded Raydium/Meteora inventory walk
- Orca / Phoenix adapters
- Kamino liquidation path
- Any signed mainnet arbitrage
- Confirmation that the 320-account WebSocket budget is enough for 8,103
  monitored pools

Logs:

- `data/measurements/mainnet-discovery-scan-unlimited-2026-12-20.jsonl`
- `data/measurements/mainnet-cu-probe-discovery-2026-12-20.json`
- `data/measurements/mainnet-segment-readonly-discovery-2026-12-20.log`
