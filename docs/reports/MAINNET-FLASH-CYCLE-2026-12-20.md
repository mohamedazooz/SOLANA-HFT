# Mainnet two-pool flash-cycle attempt — 2026-12-20

Cluster: `mainnet-beta`. Date: 2026-12-20. Working tree: dirty `main`.
No pull was performed. The operator asked for a complete two-pool flash-loan
execution. No arbitrage transaction was signed or submitted, because no
candidate passed simulation and the profit gate.

This run is not evidence of profitability.

## Scope

- Read/quote: `segment_mainnet_readonly` on known SOL/USDC pools.
- Bounded CU/flash simulation: `cu_probe` on the full inventory, then on a
  focused SOL/USDC inventory.
- Live search: canary `--max-live-submits 1 --max-runtime-secs 600`.
- Send rule: simulate first. Do not send an unprofitable or failed-simulation
  arbitrage.

`.env` still has `SOLANA_CLUSTER=devnet`. Process environment forced
`mainnet-beta`. Secrets were not printed.

## RPC and wallet

`bot --probe-rpc` with live submit forced off. Six HTTP hosts answered
`getEpochInfo` on epoch 1120, slots `483841629`–`483841646`.

Wallet `2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n` confirmed balance
before and after: `24,953,235` lamports. Delta `0`.

## Quote versus live snapshot

Command: `cargo run -p bot --example segment_mainnet_readonly --offline`

- slot `483841718`
- host `mainnet.helius-rpc.com`
- DLMM `GJA5EuRNESccQ86yTzBNKNz2JxMZhW6Z6xbmQyk7mLjQ` quote_in `1000000`:
  X_TO_Y `59308`, Y_TO_X `16114847`
- CLMM `3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv` quote_in `1000000`:
  X_TO_Y `59759`, Y_TO_X `16720232`
- CPMM `fAjTnZ9QqJkUmrr8cXutkYhpVge2qqtSZNt9qKn7YC2` quote_in `1000000`:
  X_TO_Y `59785`, Y_TO_X `15942538`
- CLMM→DLMM sizing on loan `1_000_000`: marginal spread rejected the route
- process refused to sign, send, bundle, or tip

## Inventory walk

`data/discovery-inventory.json` has 6,629 pools: DLMM 2000, DAMM v2 2000,
CLMM 2000, CPMM 629. Orca and Pump are not in this inventory.

Unfiltered `cu_probe` walks DAMM pairs first. 32 and 128 candidate walks
stayed on DAMM pool `8Pm2kZpnxD3hoMmt4bjStX2Pw2Z9abpbHzZxMPqxPmie`. Every
one of those candidates failed closed: zero output, DAMM price-range
violation, or marginal spread reject. `best` was `null`.
`transaction_submitted` was `false`.

## Focused SOL/USDC flash simulation

Inventory: `data/measurements/sol-usdc-two-pool-inventory.json`.
`CUPROBE_MAX_CANDIDATES=16`. 147 two-pool candidates were available.

Best candidate:

- pools CLMM `3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv` /
  DLMM `5rCf1DM8LjKTw4YqhnoLcngyZYeNnQqztScTogYHAS6`
- loan mint USDC, loan amount `4`, repayment `5`
- `gross_profit_raw=-3`, `net_profit_raw=-304`
- `execution_eligible=false`
- status `no_positive_size_after_modeled_costs`
- snapshot slot `483848172`

Simulation of that complete flash cycle:

- Kamino `FlashBorrowReserveLiquidity` succeeded, `35422` CU
- Raydium CLMM `SwapV2` succeeded, `43732` CU
- Meteora DLMM `Swap` failed: `ExceededAmountSlippageTolerance` `6003` /
  `0x1773`
- `units_consumed=113430`
- `transaction_submitted=false`

The other simulated candidates in that walk also reported
`net_profit_raw=-304` and failed the second swap. No candidate had a
positive net after modeled costs.

## Canary search

Process env only: `SOLANA_CLUSTER=mainnet-beta`, `APP_MODE=canary`,
`CONFIG_PROFILE=canary`, `ENABLE_LIVE_SUBMIT=true`,
`MAX_TRADES_PER_MINUTE=1`, `I_UNDERSTAND_LIVE_TRADING=1`,
`JITO_BUNDLE_ENABLED=false`, `MAX_SLOT_SKEW=2`,
`DISCOVERY_MAX_POOLS_PER_DEX=8`. CLI: `--max-live-submits 1
--max-runtime-secs 600`.

- start slot `483843935`
- `loops=792`, `inventory_pools=32`, `landing=LiveSubmit`
- signer loaded for `2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n`
- WebSocket `accountSubscribe` timed out and the feed rebuilt
- Helius HTTP fetch failed and the provider cooled down
- loops were skipped: `snapshot incoherent` with spreads from `280` to
  `1309` slots
- later HTTP rebuilds failed: `no healthy provider available`
- exit: `max runtime reached before a live submit`
- no arbitrage signature

## Why no flash-loan send occurred

A complete flash cycle was built and simulated. It was not sent because:

1. Modeled net profit was negative (`-304` USDC raw on the best focused
   candidate).
2. Simulation failed on the second swap.
3. The canary never produced a coherent executable snapshot.

Sending that cycle would have spent fees on a losing, failing transaction.

## Secrets

`.env` contains plaintext signing material and provider keys. Values are not
repeated here. Rotate if this file has been copied or shared.

## Not done

- Full 163,450-candidate walk
- Successful flash-arb simulation or arbitrage submit
- Jito bundle landing
- Orca / Pump live inventory
- A 1-lamport self-transfer landing probe; that would not be a flash-loan arb

Logs:

- `docs/reports/_mainnet-probe-rpc-flash-2026-12-20.log`
- `docs/reports/_mainnet-segment-readonly-flash-2026-12-20.log`
- `docs/reports/_mainnet-cu-probe-flash-32-2026-12-20.log`
- `docs/reports/_mainnet-cu-probe-flash-128-2026-12-20.log`
- `docs/reports/_mainnet-cu-probe-sol-usdc-flash-2026-12-20.log`
- `docs/reports/_mainnet-canary-flash-2026-12-20.log`
