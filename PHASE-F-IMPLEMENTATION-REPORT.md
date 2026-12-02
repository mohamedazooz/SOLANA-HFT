# Phase F — BinArray correctness, VPS handoff and runtime packaging

## Scope

Phase F focuses on Meteora DLMM BinArray correctness and a reproducible Ubuntu 24.04 VPS handoff. It preserves the existing official Meteora Rust `commons` dependency pinned at the reviewed git revision; it does not replace protocol quote math or add unbenchmarked dependencies.

## Code changes

1. `MeteoraDlmmAdapter::mainnet_with_bin_array_cap` accepts the runtime `risk.max_bin_arrays_per_swap` cap. The configured cap is passed directly to the official directional array-selection helper; default is four arrays.
2. `build_dex_router` now passes `risk.max_bin_arrays_per_swap` into the Meteora adapter instead of leaving the adapter hardcoded at four arrays.
3. `load_quote_state` validates bitmap-extension parent pool, BinArray snapshot key, BinArray parent pool, PDA/index correspondence and duplicate indexes.
4. The depth walker keeps a current-array cursor and scans the bounded (default four) array set only when crossing an array boundary. It no longer allocates/re-hashes a temporary `HashMap<i64, &BinArray>` for each depth query; the official Pubkey-keyed HashMap is preserved.
5. Depth traversal remains direction-aware: X->Y descends from active_id; Y->X ascends. It walks only hydrated arrays and never fabricates missing state.
6. README, BinArray engineering specification and VPS deployment/handoff material were added.

## BinArray policy

- 70 bins per array.
- SDK-derived signed index and PDA; no hand-written truncating division for negative IDs.
- Directional fetch count and hard cap: 4 arrays by default (`risk.max_bin_arrays_per_swap`).
- More arrays are not automatically better. Raise only after transaction-size, loaded-data, CU, latency and quote-parity measurements.
- Inline bitmap covers indexes -512..=511; bitmap extension handles outside range. Bitmap semantics remain delegated to the pinned official SDK.

The selection count is currently fixed from the risk configuration; adaptive quote-error-driven refetch is intentionally not claimed or implemented. It needs typed SDK error classification and complete account hydration before a second quote attempt.

## VPS package

`deploy/vps/` contains:
- `bootstrap-ubuntu-24.04.sh`: OS dependencies, Rust stable toolchain, service user/directories, systemd installation, safe config/env templates.
- `build-release.sh`: fmt/check/clippy/test/build gates; run as the non-root build user.
- `install-binary.sh`: privileged binary installation and service restart.
- `solana-hft.service`: hardened systemd unit.
- `config.shadow.example.json` and `bot.env.example`: shadow-only starter configuration.

The service uses `/var/lib/solana-hft` for durable journal/ledger state. Do not run two instances against the same journal path. Keep RPC credentials in the protected EnvironmentFile and never commit them.

## Validation status

Static source review and repository hygiene checks can be run in this environment, but this execution container does not provide `cargo`, `rustc` or `rustfmt`. Therefore Phase F is **not claimed Rust-compiled or test-passed here**. The VPS `build-release.sh` is the required reproducible gate and exits on the first failure.

Before merging or running shadow:
1. Run the four Cargo gates on Ubuntu 24.04 with Rust stable.
2. Add/execute differential fixtures for negative bin IDs, array boundaries, sparse bitmaps, extension boundaries, and 2+ array quote parity.
3. Confirm `risk.max_bin_arrays_per_swap` and final Transaction V1 size/loaded-account/CU budgets on intended pools.
4. Run provider reconnect/fault injection and a 24-hour shadow soak.

## Operational status

`APP_MODE=shadow`, `SIGNER_BACKEND=disabled`, `ENABLE_LIVE_SUBMIT=false`. No live transaction broadcast is authorized by this package. No GitHub branch, commit, or PR was created by this handoff.
