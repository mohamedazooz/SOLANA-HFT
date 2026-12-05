# Execution Summary — Slot Coherence Fixes + Verified Devnet Shadow Cycle

Date: 2026-12-05 · Branch: `vibe/slot-coherence-2abae1` · Cluster: Devnet · Mode: Shadow (SimulateOnly)

## Problem

All 50 configured loops produced zero opportunities. Root cause (verified in `bot.log`):

- 49/50 loops failed pre-evaluation with `snapshot incoherent: spread N slots` (N grew 3 → 39 within ~9s).
- Cause: HTTP `getMultipleAccounts` tags accounts with the **context slot at fetch time**
  (`apps/bot/src/main.rs` `RpcFetcher::get_multiple`), while WebSocket notifications tag accounts
  with the **notification slot** (`crates/arb-ingestion/src/data_feed.rs`). After the startup cycle
  (the only full HTTP refresh), idle accounts froze at the fetch-time slot while hot accounts
  advanced with every WS notification. `AccountStore::bundle` (`crates/arb-state/src/lib.rs`)
  enforces `spread <= MAX_SLOT_SKEW` as a hard bound; with `MAX_SLOT_SKEW=2` any bundle mixing a
  hot and an idle account failed once 2 slots had passed — permanently, because post-startup
  cycles ran with `refresh_accounts=false`.

## Fixes (A + B + C)

1. **A — env limit raised**: `MAX_SLOT_SKEW=250` documented in `.env.example`
   (~100s of inter-account drift at a 400ms cadence; on-chain slippage bounds remain the real
   safety net).
2. **B — coherent same-context refetch retry**: on `SnapshotRejection::Incoherent`, both the
   loop bootstrap bundle and `build_loop_accounts` now refetch the loop's keys in one
   same-context HTTP round (`Bot::refresh_loop_keys`) and retry the bundle once
   (`apps/bot/src/main.rs`). Mirrors the scanner's proven single-context coherent snapshot.
3. **C — periodic full refresh**: new `ACCOUNT_REFRESH_SECS` (default 0 = startup + reconnect
   only, matching the env-only defaults policy). WS-driven cycles pass `refresh_accounts=true`
   whenever the period elapses (`Bot::account_refresh_due`).

## Verification

- `cargo fmt --all -- --check` — pass
- `cargo clippy --workspace --all-targets --locked -- -D warnings` — pass
- `cargo test --workspace --locked` — 411 passed, 0 failed
  (incl. extended `runtime_env_overrides_drive_the_full_unlock_policy` for `ACCOUNT_REFRESH_SECS`)

## Runtime evidence (`bot2.log`, Devnet, slot 529833639+)

| Metric | Before (bot.log) | After (bot2.log) |
|---|---|---|
| Incoherent-spread rejections | 49 | **0** |
| Loops reaching the optimizer | 0 | **37 per cycle** |
| Optimizer candidates evaluated per loop | — | 126–128 (all infeasible → honest no-opportunity) |
| Missing-snapshot rejections (accounts absent from getMultipleAccounts) | — | 8 |
| HTTP 429 (priority-fee poll, public devnet RPC) | — | 3 |

Remaining rejections are legitimate: Devnet pools carry no profitable cross-DEX arbitrage at
measurement time, and 8 loops reference discovered accounts the RPC does not return.

## Notes

- The run idleled after cycle 1 (event-driven cycles; quiet Devnet feed) and was stopped at the
  300s command timeout. No transaction was signed or submitted (`landing=SimulateOnly`).
- Pool-monitoring change in `scan_multi.rs` (top-N most liquid pools per DEX, empty-vault
  filtering) rides in the same PR, committed separately.
