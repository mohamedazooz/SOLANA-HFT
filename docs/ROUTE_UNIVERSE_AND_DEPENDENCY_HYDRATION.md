# Multi-hop Route Universe and Dependency Hydration

## Implemented

- The bot now loads the ranked pool inventory independently of the generated two-pool loops. The route graph can therefore include singleton pairs as intermediate hops.
- Inventory metadata contributes topology only. Each candidate pool is checked against its actual account snapshot through the DEX adapter, including decoded mint pair and direction, before dependency discovery or quoting.
- Multi-hop starts include the selected Kamino reserves for mints represented in the route universe. Reserve identity stays part of route identity; the oracle uses a deterministic primary reserve per mint for cost conversion.
- Candidate hydration is bounded and round-robin: up to 128 candidates scanned, 24 ready routes, 32 new account subscriptions, and up to 8 dependency-discovery rounds per cycle. Required and optional keys are distinguished; bundles must pass the configured slot-skew and staleness checks.
- `WS_MAX_ACCOUNT_SUBS` is now enforced globally across WebSocket shards. Invalid/zero values fall back to 1,024; values are capped at 10,000. `.env.example` documents the setting.

## Inventory and capacity snapshot

At the time of this check, `data/discovery-inventory.json` contained 6,629 pool records and 299 Kamino reserve records. With `SCAN_MAX_POOLS_PER_DEX=500`, the selected route universe contains up to 2,000 ranked pool records. The current two-leg candidate selection produced 963 selected pool records across 440 pair groups.

The initial tracked set was recalculated from the inventory and generated two-leg loops: 900 unique account keys including the Clock sysvar. With `WS_MAX_ACCOUNT_SUBS=1024`, this leaves capacity for 124 additional accounts before the global subscription ceiling is reached.

## Read-only network checks

- HTTP `getVersion`, `getSlot`, and `getGenesisHash` were queried using the configured RPC endpoint. The genesis hash matched Mainnet; a later `getMultipleAccounts` check returned all 4 requested sample accounts at confirmed slot 480245243.
- A WebSocket probe attempted account subscriptions using the configured endpoint and the available fallback endpoints from `.env`. Seven unique endpoint values were tried; none completed a working connection/subscription probe. The primary endpoint reported a connection failure; one fallback timed out.
- Consequently, HTTP account existence is verified for the sample only. Live WebSocket account notifications, dependency hydration, and per-route subscription completion have **not** been verified on this machine yet.

## Validation

- `cargo +stable test --quiet --locked --offline -p arb-executor --lib -p bot --bin bot --features bot/windows-openssl-vendored`: 39 executor tests passed, 1 benchmark ignored; 41 bot tests passed.
- `cargo +stable clippy --quiet --locked --offline -p bot --bin bot --features windows-openssl-vendored -- -D warnings`: passed.
- `cargo +stable fmt --all -- --check` and `git diff --check`: passed.
- Windows linking emits non-fatal OpenSSL `LNK4099` warnings because the vendored static PDB is missing.

## Remaining operational work

1. Implement subscription leases and `accountUnsubscribe`/task cancellation so transient route dependencies can be evicted and their `AccountStore` snapshots removed safely. The current 1,024-account cap rejects further subscriptions when full; it does not yet recycle old route dependencies.
2. Re-run the WSS probe after restoring a reachable Mainnet WebSocket endpoint. Then verify initial account notifications, dynamic dependency hydration, reconnect restoration, and slot-coherent multi-hop quoting.
3. Exercise route quote, transaction construction, simulation, CU measurement, and fee/tip accounting with a controlled Devnet route before considering any live execution.

No bot runtime, signer, transaction submission, or production trading flow was run during this work. The local `.env` was read selectively for configuration and endpoint use; it was not edited.