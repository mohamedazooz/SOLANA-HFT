# Mainnet flash-loan canary — 2026-12-15

No transaction was signed or submitted.

## Scope

One SOLANA-HFT process, mainnet-beta, Kamino flash-loan path already in the
engine. Process environment only: `APP_MODE=canary`, `CONFIG_PROFILE=canary`,
`ENABLE_LIVE_SUBMIT=true`, `MAX_TRADES_PER_MINUTE=1`,
`I_UNDERSTAND_LIVE_TRADING=1`, `JITO_BUNDLE_ENABLED=false`. CLI:
`--max-live-submits 1 --max-runtime-secs 1200`. Those flags were not written
into `.env` or `config.json`.

Canary ceilings were left as coded: notional `100_000_000` raw units, daily
loss `0.1` SOL, at most 10 trades per minute before the process override of 1.
Jito bundles stayed off.

## Preflight

`cargo build -p bot --release` finished in 5m 25s, exit 0.

`bot --probe-rpc` returned exit 0. Six HTTP endpoints answered `getEpochInfo`
on mainnet-beta (slot about `481822835`).

Signer backend was the existing env keypair. Public wallet
`2Cby3xFT48ifATWhqDVmpnMCe4tiXvY8MtGFWYDfec7n`. Confirmed balance before the
search: `24,958,235` lamports (`0.024958235` SOL). The kill-switch marker file
was not present.

## Attempts

1. Default WebSocket `wss://solana-rpc.publicnode.com` with the full inventory
   (`16,700` loops, `1,686` initial accounts) exited 1. `accountSubscribe`
   acknowledgements timed out after 15 seconds. No signature.
2. Dedicated `wss://ws.solami.dev` failed to connect, then
   `wss://api.mainnet-beta.solana.com` closed the socket during subscribe.
   Exit 1. No signature.
3. Search that completed: Helius WebSocket primary, Shyft fallback,
   `DISCOVERY_MAX_POOLS_PER_DEX=8`, `SCAN_MAX_POOLS_PER_DEX=8`. Startup log:
   `cluster=MainnetBeta app_mode=Canary landing=LiveSubmit loops=24
   inventory_pools=32 initial_tracked_accounts=11`. Subscriptions installed.
   Exit 0 at `2026-12-15T13:49:12Z` with `max runtime reached before a live
   submit`.

## Quote evidence

From `2026-12-15T13:29:31Z` through `2026-12-15T13:34:57Z` the discovery funnel
ran with ready loops. The strongest recorded line in that window was
`exact_priced=8 profit_calculated=5 above_min_profit=0`. No line recorded
`above_min_profit` above 0. At `2026-12-15T13:35:26Z` the Helius
`slotSubscribe` stream ended. The log shows no `WebSocket reconnected` line.
Later fallbacks closed. The process stayed up until the 1200 second cap and
did not sign.

Confirmed balance after exit, slot `481829811`: still `24,958,235` lamports.

## Tests

On this branch, after the latch was ported onto `origin/main`:

`cargo test -p bot --bin bot live_submit`: 4 passed.

`cargo test -p arb-config -p arb-executor -p bot`: exit 0.

- `arb-config` lib: 40 passed
- `arb-config` pins: 2 passed
- `arb-executor`: 44 passed, 1 ignored
- `bot`: 65 passed, including the four `live_submit` tests
- `generate_loops`: 3 passed
- `scan_multi`: 55 passed
- `ws_probe`: 3 passed

The first full-suite attempt failed five `arb-config` tests because the process still had canary environment variables set. The same command passed after those variables were removed. `cargo clippy` was not run.

## Still open

This run does not close production gates 6, 7, 10, 11, or 13. The feed did not
stay healthy for the whole window. A positive net after every fee was not
observed, so the submit latch was not exercised on mainnet.
