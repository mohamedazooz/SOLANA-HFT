# Multi-hop Route Universe and Dependency Hydration

## Phase 3 implementation (December 11, 2026)

- The route graph is constructed from the complete selected inventory, independently of generated two-pool loops. Singleton mint pairs remain eligible as intermediate hops.
- Inventory metadata contributes topology only. Each candidate still passes `route_matches_snapshot` against actual hydrated pool accounts, including token mint pair and direction, before dependency discovery or quoting.
- `RouteGraph` tracks unique pool identities. Duplicate inventory rows cannot inflate `pool_count` or create duplicate directional edges.
- The hydration cursor advances by the number of routes actually examined. A cycle that stops early at its ready-route or subscription limit resumes at the first unexamined candidate rather than skipping the rest of the requested scan window.
- Each hydration cycle collects required and optional dependency keys into ordered sets. Requests are deduplicated against both the batch and already-subscribed keys; the ingestion provider also deduplicates defensively.
- Temporary route dependencies have a 32-hydration-cycle lease. Configured loop accounts, Clock, and bootstrap subscriptions are protected. Expired candidates must be subscribed, inactive in the current hydration window, unprotected, and are selected least-recently-used first.
- Eviction performs real Solana `accountUnsubscribe` from the owning account task. The task is cancelled and joined; if the server does not acknowledge within 5 seconds, the feed is marked for WebSocket-session rebuild rather than silently treating it as healthy.
- After release, the bot removes the keys from its tracked set, optional Yellowstone key set, and `AccountStore` snapshots without rewinding the store head slot.
- Shards retain account-to-shard ownership. Newly requested keys reuse free capacity on any existing shard, and empty secondary sockets are dropped and their indices compacted. The global `WS_MAX_ACCOUNT_SUBS` limit remains enforced.

## Original route-universe implementation

- The bot now loads the ranked pool inventory independently of the generated two-pool loops. The route graph can therefore include singleton pairs as intermediate hops.
- Inventory metadata contributes topology only. Each candidate pool is checked against its actual account snapshot through the DEX adapter, including decoded mint pair and direction, before dependency discovery or quoting.
- Multi-hop starts include the selected Kamino reserves for mints represented in the route universe. Reserve identity stays part of route identity; the oracle uses a deterministic primary reserve per mint for cost conversion.
- Candidate hydration is bounded and round-robin: up to 128 candidates scanned, 24 ready routes, 32 new account subscriptions, and up to 8 dependency-discovery rounds per cycle. Required and optional keys are distinguished; bundles must pass the configured slot-skew and staleness checks.
- `WS_MAX_ACCOUNT_SUBS` is now enforced globally across WebSocket shards. Invalid/zero values fall back to 1,024; values are capped at 10,000. `.env.example` documents the setting.

## Inventory and capacity snapshot

At the time of this check, the **local, git-ignored** `data/discovery-inventory.json` contained 6,629 pool records and 299 Kamino reserve records: 2,000 DAMM v2, 2,000 Meteora DLMM, 2,000 Raydium CLMM, and 629 Raydium CPMM. With a 500-pool per-DEX selector limit, this local inventory yields 2,000 selected route-universe pools. This ignored local snapshot is not a CI input or committed source artifact.

The current two-leg candidate selection produced 963 selected pool records across 440 pair groups. That smaller two-leg subset is distinct from the 2,000-pool full route universe.

The initial tracked set was recalculated from the inventory and generated two-leg loops: 900 unique account keys including the Clock sysvar. With `WS_MAX_ACCOUNT_SUBS=1024`, this leaves capacity for 124 additional accounts before the global subscription ceiling is reached.

## Read-only network checks

- HTTP `getVersion`, `getSlot`, and `getGenesisHash` were queried using the configured RPC endpoint. The genesis hash matched Mainnet; a later `getMultipleAccounts` check returned all 4 requested sample accounts at confirmed slot 480245243.
- A WebSocket probe attempted account subscriptions using the configured endpoint and the available fallback endpoints from `.env`. Seven unique endpoint values were tried; none completed a working connection/subscription probe. The primary endpoint reported a connection failure; one fallback timed out.
- Consequently, HTTP account existence is verified for the sample only. Live WebSocket account notifications, dependency hydration, and per-route subscription completion have **not** been verified on this machine yet.

## Phase 3 proof and validation

New regression tests prove:

- 2,000 selected pools (500 from each of four synthetic DEX groups) all enter the route graph exactly once and both swap directions are present.
- Duplicate graph registration is idempotent.
- A 2,048-route queue with a 32-route early-stop budget visits every candidate before wraparound.
- Expired subscription candidates are least-recently-used and exclude protected, active, recent, and already-unsubscribed keys.
- Duplicate subscription requests and already-subscribed accounts are filtered.
- Freed shard capacity is reused; an empty secondary feed shard can be removed.
- Unsubscribing all keys does not disable ChannelAccountFeed's subscription filter.
- Snapshot eviction removes only requested keys and does not rewind the store head slot.

Latest local validation on Windows:

```powershell
cargo +stable test --locked --offline -p arb-strategy -p arb-state -p arb-ingestion -p bot --all-targets --features bot/windows-openssl-vendored
cargo +stable clippy --locked --offline -p arb-strategy -p arb-state -p arb-ingestion -p bot --all-targets --features bot/windows-openssl-vendored -- -D warnings
cargo +stable fmt --all -- --check
git diff --check
```

**Result: 296 passed, 0 failed, 0 ignored.** Clippy with `-D warnings`, formatting, and whitespace validation all passed. Windows linking still emits non-fatal OpenSSL `LNK4099` PDB warnings.

## Remaining operational work

1. Re-run a read-only WSS soak against a reachable endpoint. Record initial account notifications, actual `accountSubscribe`/`accountUnsubscribe` acknowledgements, reconnect restoration, queue wait time, deferred dependency count, actual shard count, and tracked-account high-water mark over multiple hydration cycles. No live WSS round-trip was established during this phase.
2. Verify that every selected live pool can resolve its on-chain pool account, mints, reserves, BinArrays/TickArrays, and bitmap-extension dependencies, then measure route-ready rate and quote parity.
3. Continue with controlled Devnet route construction, simulation, CU measurement, and fee/tip accounting only after live account hydration has been observed.

No bot runtime, signer, transaction submission, or production trading flow was run during this work. The local `.env` was read selectively for configuration and endpoint use; it was not edited.