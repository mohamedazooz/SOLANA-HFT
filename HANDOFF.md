# SOLANA-HFT — Engineering Handoff

## Current state

- Repository: `mohamedazooz/SOLANA-HFT`
- Last known upstream main commit at handoff preparation: `513808532e18711bc6728b2f4f95e19cafb3d4dc` (PR #12 merge).
- Package: Phase E baseline plus Phase F BinArray hardening and VPS deployment assets.
- Execution posture: read-only/shadow only; no live submission.
- Transaction format: Transaction V1 only; no V0/ALT fallback.
- Protocol quote source: pinned Meteora `commons` Rust SDK; do not replace with local approximate math.

## What changed in Phase F

See `PHASE-F-IMPLEMENTATION-REPORT.md` and `docs/21-meteora-bin-array-engineering.md`.

Key code points:
- `crates/arb-meteora-dlmm/src/lib.rs`: pool/PDA/index validation, allocation-free bounded array cursor in depth traversal, direction-aware bin walk, configurable hard cap.
- `apps/bot/src/main.rs`: runtime `risk.max_bin_arrays_per_swap` now controls the Meteora adapter cap.
- `deploy/vps/`: Ubuntu 24.04 bootstrap, build gates, install script, systemd unit and safe config templates.

## VPS setup — Ubuntu 24.04

1. Clone/extract the repository to a build-user-owned directory.
2. Run `sudo deploy/vps/bootstrap-ubuntu-24.04.sh` from that checkout.
3. Edit `/etc/solana-hft/config.json`; replace the wallet placeholder with the simulation wallet public key.
4. Edit `/etc/solana-hft/bot.env`; set a paid HTTP RPC and JSON-RPC PubSub WebSocket endpoint. Keep `APP_MODE=shadow`, `SIGNER_BACKEND=disabled`, `ENABLE_LIVE_SUBMIT=false`.
5. As the non-root build user, run `deploy/vps/build-release.sh`. It runs fmt, check, clippy, tests and release build with `--locked`. On a 2-vCPU/4-GB host keep `CARGO_BUILD_JOBS=1` if memory pressure occurs. Optionally set `HFT_NATIVE_CPU=1` when compiling and running on the same VPS CPU; that binary is CPU-specific and should not be copied to a different host.
6. Only if all gates pass, run `sudo deploy/vps/install-binary.sh`.
7. Inspect `systemctl status solana-hft` and `journalctl -u solana-hft -f`.

Do not put RPC secrets in Git. The service user can write only to `/var/lib/solana-hft`; config and environment files are root-owned and group-readable. Geographic proximity to the intended Solana/Jito regions and provider peering materially affect end-to-end HFT latency; a successful VPS build alone does not establish low-latency execution.

## BinArray operating policy

- 70 bins per array.
- `active_id` and `bin_step` come from the live `LbPair` snapshot.
- X->Y walks down bin IDs; Y->X walks up.
- Directional SDK selection count: configured cap, 4 by default (`risk.max_bin_arrays_per_swap`).
- The count is a bounded operating parameter, not a universal liquidity guarantee.
- No universal array count guarantees capacity. Raise the cap only after measured transaction-size, loaded-account-data, CU, and quote-parity evidence.
- Bitmap bits identify BinArray indexes, not individual bin IDs. Inline range is -512..=511; extension handles outside.
- Missing or mismatched arrays fail closed. This version uses a fixed configured count; adaptive quote-error-driven refetch is not yet implemented.

## Required acceptance gates

- `cargo fmt --all -- --check`
- `cargo check --workspace --all-targets --locked`
- `cargo clippy --workspace --all-targets --locked -- -D warnings`
- `cargo test --workspace --all-targets --locked`
- Differential Meteora SDK quote tests for both directions, negative IDs, boundary crossing, sparse bitmap, bitmap extension and Token-2022 transfer fees.
- Transaction V1 size, loaded account bytes, CU, simulation and latency p50/p95/p99 benchmarks.
- 24-hour mainnet shadow soak, no broadcast.

## Known remaining blockers

1. This handoff has not been Rust-compiled in the current build container; VPS CI is mandatory.
2. Add differential BinArray/bitmap-extension boundary fixtures before considering the BinArray work fully closed; consider adaptive refetch only with typed SDK errors and atomic snapshot hydration.
3. Non-WSOL realized-PnL valuation still needs a freshness-bounded independent oracle.
4. Token-2022 withheld-fee reconciliation needs explicit support/tests or a strict mint allowlist.
5. JSON durable snapshots and synchronous pre-dispatch persistence need latency benchmarks and likely WAL migration.
6. Yellowstone Geyser gRPC is not wired into the current JSON-RPC PubSub ingestion layer; treat it as a separate integration project, not an environment-variable swap.
7. No 24-hour shadow soak or live canary has been performed by this handoff.

## Next agent instructions

Read in order: `AGENTS.md`, `README.md`, `HANDOFF.md`, `PHASE-F-IMPLEMENTATION-REPORT.md`, `docs/21-meteora-bin-array-engineering.md`, `docs/19-finalized-transaction-reconciliation.md`, `docs/10-bot-operations.md`.

First task: run the VPS build gates and fix every compiler/test failure. Then implement the missing BinArray differential tests against the exact pinned `commons` revision. Do not enable live mode or change the SDK pin without a reviewed ADR and parity report.
