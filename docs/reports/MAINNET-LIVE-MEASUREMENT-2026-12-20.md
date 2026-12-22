# Mainnet live measurement — 2026-12-20

Cluster: `mainnet-beta`. Date: 2026-12-20. Working tree: dirty `main` at
`ac23ca362c6c91a155d081fe79569877e780b474`, 5 commits behind `origin/main`.
No pull was performed.

This run measured live reads, quotes, `simulateTransaction` CU, a bounded
canary search, and one signed landing probe. It is not evidence of
profitability.

## Scope

- Read/simulate: Raydium CPMM, Raydium CLMM, Meteora DLMM, DAMM v2, Kamino flash.
- Quote-vs-chain: `segment_mainnet_readonly` on known SOL/USDC pools.
- CU/flash: `cu_probe` with `CUPROBE_MAX_CANDIDATES=8` per DEX filter.
  Inventory had 163,450 two-pool candidates. A full walk was not run.
- Send path 1: canary `--max-live-submits 1 --max-runtime-secs 300`.
- Send path 2: one simulated 1-lamport self-transfer, because the canary
  found no execution-eligible arbitrage.

`.env` still has `SOLANA_CLUSTER=devnet`. Process environment forced
`mainnet-beta` for every command. Secrets were not printed.

## RPC and wallet

`bot --probe-rpc` with live submit forced off: six HTTP endpoints answered
`getEpochInfo` on epoch 1119.

| Host | Slot | Latency |
| --- | --- | --- |
| `mainnet.helius-rpc.com` | 483754278 | 721 ms |
| `rpc.fra.shyft.to` | 483754281 | 555 ms |
| `solana-mainnet.g.alchemy.com` | 483754284 | 639 ms |
| `solana.api.onfinality.io` | 483754291 | 2201 ms |
| `rpc.solami.dev` | 483754296 | 656 ms |
| `rpc.solami.dev` | 483754301 | 1039 ms |

Wallet `2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n` confirmed balance
before the landing probe: `24,958,235` lamports.

## Live Kamino reserve

Adapter decode of `d4A2prbA2whesmvHaL88BH6Ewn5N4bTSU2Ze8P6Bc4Q` at slot
`483754481`, host `mainnet.helius-rpc.com`:

- status `0` (active)
- emergency `false`
- mint WSOL, decimals `9`
- available liquidity `332,290,487,099,834`
- live `flash_loan_fee_sf` `11,529,215,046,068`

A CLMM probe later sized loan `1024` and repayment `1025`, which matches the
on-chain minimum flash fee of 1 raw unit on a tiny borrow. The live sf value
is reserve state, not a global constant.

## Quote versus live snapshot

Command: `cargo run -p bot --example segment_mainnet_readonly --offline`

- slot `483753250`
- host `mainnet.helius-rpc.com`
- CPMM discovery found `fAjTnZ9QqJkUmrr8cXutkYhpVge2qqtSZNt9qKn7YC2`
- DLMM `GJA5EuRNESccQ86yTzBNKNz2JxMZhW6Z6xbmQyk7mLjQ` quote_in `1000000`:
  X_TO_Y out `57861`, Y_TO_X out `16517718`
- CLMM `3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv` quote_in `1000000`:
  X_TO_Y out `59788`, Y_TO_X out `16712133`
- CPMM same size: X_TO_Y out `59613`, Y_TO_X out `15987420`
- CLMM→DLMM route: marginal spread rejected sizing
- process refused to sign, send, bundle, or tip

## CU and flash-cycle simulation

All `cu_probe` summaries recorded `transaction_submitted: false`.

| Filter | Probed | Simulated | Result |
| --- | --- | --- | --- |
| unfiltered first 8 | 8 | 0 | DAMM v2 pairs; pool change or no feasible size |
| Raydium-CPMM | 1 | 0 | unique-pair filter left one pair; marginal spread reject |
| Raydium-CLMM | 8 | 2 | best CU `130242`; second swap `TooLittleOutputReceived` `6018` / `0x1782`; quoted min out `16025`, observed `1002` |
| Meteora-DLMM | 8 | 4 | CU `108543`, `108505`, `108543`, `561713`; `ExceededAmountSlippageTolerance` `6003` / `0x1773` |
| DAMM-V2 | 8 | 0 | no liquidity in range, price-band reject, or marginal spread reject |

CLMM best candidate: pools
`3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv` /
`CYbD9RaToYMtWKA7QZyoLahnHdWq553Vm62Lh6qWtuxq`, loan `1024` WSOL,
`net_profit_raw=-5023`. Flash borrow succeeded (`35466` CU). First CLMM
`SwapV2` succeeded (`46929` CU). Second `SwapV2` failed. Loan ATA existed
with pre-balance `0`; post-balance was unavailable because simulation failed.

DLMM best candidate: pools
`5rCf1DM8LjKTw4YqhnoLcngyZYeNnQqztScTogYHAS6` /
`BGm1tav58oGcsQJehL9WXBFXF7D27vZsKefj4xJKD5Y`, loan `94996440669`,
`net_profit_raw=-108171462`. Flash borrow succeeded (`37195` CU). First DLMM
swap succeeded (`31577` CU). Second swap failed slippage.

USDC-loan candidates repeatedly failed Kamino WSOL valuation / route bridge.

These CU numbers are failed-simulation measurements, not successful arb
execution costs.

## Canary search

Process env only: `SOLANA_CLUSTER=mainnet-beta`, `APP_MODE=canary`,
`CONFIG_PROFILE=canary`, `ENABLE_LIVE_SUBMIT=true`,
`MAX_TRADES_PER_MINUTE=1`, `I_UNDERSTAND_LIVE_TRADING=1`,
`JITO_BUNDLE_ENABLED=false`, `DISCOVERY_MAX_POOLS_PER_DEX=8`,
`SCAN_MAX_POOLS_PER_DEX=8`. CLI: `--max-live-submits 1 --max-runtime-secs 300`.

- start slot about `483754551`
- `loops=792`, `inventory_pools=32`, `landing=LiveSubmit`
- signer loaded for `2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n`
- first cycle: incoherent snapshot spread `356` slots
- later cycles: repeated `snapshot incoherent: spread 4 slots` and `1 slots`
- last funnel: `ready=0 exact_priced=0 above_min_profit=0 execution_eligible=0`
- exit: `max runtime reached before a live submit`
- wallet balance after canary still `24,958,235`

The canary did not sign an arbitrage transaction.

Startup restored `recovered=1` from the submission journal WAL. The unresolved
record is the historical Devnet signature
`7Xj8vPGnBxoDw4DJaT1qqqhRFTs1r9wkVpmZ4w9wwDozs49ifmpJXpNHNBFP7CvzXa41ttpwhrmGg7wdajCyuNA`,
still marked unreconciled. Telegram `getUpdates` returned HTTP 409.

## Landing probe

Because no arbitrage passed simulation and risk gates, one 1-lamport
self-transfer was simulated and sent from the env wallet through
`mainnet.helius-rpc.com`.

- slot before `483756259`
- simulation: err `null`, `150` CU, `1577` ms
- `sendTransaction` accept: `1127` ms
- signature
  `hegW6H9Y5d47Aa9JxniSpHZz8cGzc5fV2YtbVgTb3XwWrvZnws4CiC7tzdgZj8hkkpJPv5Wh1vYJke8QFchayp2`
- first `getSignatureStatuses` poll at `576` ms already returned
  `confirmationStatus=finalized`, `err=null`, slot `483756277`
- processed and confirmed timestamps were not observed separately
- fee `5000` lamports
- balance after: `24,953,235` (`delta -5000`)

`sendTransaction` acceptance was not treated as landing. Finalized status and
the confirmed transaction fee are the landing evidence.

## Secrets

`.env` contains plaintext signing material and provider keys, including
`SOLANA_PRIVATE_KEY`. Values are not repeated here. Rotate if this file has
been copied or shared.

## Not done

- Full 163,450-candidate walk
- Successful flash-arb simulation or arbitrage submit
- Jito bundle landing
- DLMM Pro
- `cargo test` / clippy on this dirty tree during this measurement
- Independent processed/confirmed timestamps for the landing probe

## Follow-up at 12:15–12:23 Cairo — one live swap only if simulation passed

Scope locked with the user: Mainnet, wallet
`2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n`, canary caps, same arb set.
A signed arbitrage submit was allowed only after a passed simulation.

Preflight at slot `483765759`:

- genesis `5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d`
- balance `24,953,235` lamports
- USDC ATA `4fmKVKTqwYQaiP4WT3JNriXJakjo1aMRU4WDRwM5jGFv` amount `0`
- WSOL ATA `ApBJxqmrJVsLqdNVnnsZaPJTGrYR6awCz3tBq6z8K73E` amount `0`
- Token-2022 accounts: `0`

`cu_probe` ran with live submit forced off. Inventory had `163,450`
candidates. First pass used 8 candidates per DEX. Second pass used 16 unique
pool/loan pairs per DEX.

| Filter | Simulated | Passed |
| --- | ---: | ---: |
| CLMM first 8 | 0 | 0 |
| CPMM first 8 | 0 | 0 |
| DLMM first 8 | 8 | 0 |
| CLMM unique 16 | 10 | 0 |
| CPMM unique 16 | 0 | 0 |
| DLMM unique 16 | 13 | 0 |

CLMM simulations that ran failed `TooLittleOutputReceived` `6018`. DLMM
simulations failed `ExceededAmountSlippageTolerance` `6003`. CPMM unique walk
found one pair and rejected it on marginal spread. Some CLMM/DLMM candidates
were rejected because the pool changed during account discovery.

No arbitrage transaction was signed or submitted. Balance after the probes
remained `24,953,235` at slot `483767293`.

## Differential check — quote versus simulation

A later read-only pass recorded the quoted legs and the closing floors.
No transaction was signed or submitted.

CLMM pools `3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv` /
`2QdhepnKRTLjjSqPL1PtKNwqrUkoLee5Gqs8bvZhRdMv` at slots `483773664` and
`483773700`:

- loan `1024` WSOL, repayment `1025`, gross `-22`, net `-5022`
- quote leg A: `1024` → `61`
- quote leg B: `61` → `1003`
- closing `min_out_b` `16025`
- simulation `Left: 1003`, `Right: 16025`, error `6018`

The quoted closing output and the simulated output are the same `1003`.
`16025` equals repayment `1025` + modeled network cost `5000` +
`MIN_NET_PROFIT_LAMPORTS=10000`. The route returned less than repayment.
The `6018` reject is the close floor working, not a quote/chain mismatch.

DLMM pools `5rCf1DM8LjKTw4YqhnoLcngyZYeNnQqztScTogYHAS6` /
`BGm1tav58oGcsQJehL9WXBFXF7D27vZsKefj4xJKD5Y` at slots `483773832` and
`483773870` quoted the same path: `1024` → `61` → `1003`, with the same
`min_out_b` `16025`, and failed `6003`.

Widening slippage would not create a profit. These routes stay rejected.

## Code follow-up after the differential check

The quote matched the simulated closing output, so the close-floor reject stayed.
The code changes after that check were limited to the gaps that were still real:

- `cu_probe` now records quoted leg inputs/outputs, closing `min_out` values,
  snapshot slot, and `execution_eligible`.
- `cu_probe` retries account discovery once when a pool changes mid-hydration,
  matching the scanner path.
- Simulation limits load `MAX_SLIPPAGE_BPS` from the same risk config as the
  engine. `SCAN_SIMULATION_SLIPPAGE_BPS` remains an explicit override.
- The live scanner and executor already refuse plans below the minimum net
  profit before simulation or submit. The probe still simulates a sized plan
  so failed-floor CU stays visible, and marks `execution_eligible=false`.
