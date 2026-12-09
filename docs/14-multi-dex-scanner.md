# Multi-DEX HFT Scanner

## Scope and runtime

The Rust scanner lives at `apps/bot/src/scanner/scan_multi/mod.rs` (with submodules in `scan_multi/`) and is also exposed as the `scan_multi` binary via `apps/bot/src/bin/scan_multi.rs`.

It builds two-pool cross-DEX loops across:
- Meteora DLMM
- Raydium CLMM, including dynamic-fee pools
- Raydium CPMM
- Kamino kLend flash-loan reserves

The scanner is read-only. It does not contain a `sendTransaction` path. It can optionally construct an unsigned v1 transaction and call `simulateTransaction`; simulation is not a signature or a submission.

## Pool discovery and validation

### Mainnet

The existing PowerShell bootstrap consumes the official Meteora, Raydium, and Kamino inventory APIs. These are discovery indexes only. Every candidate is then fetched from RPC and decoded by the protocol adapter, which validates owner program, discriminator/layout, mints, token-program ownership, vault relationships, status, and required quote dependencies.

Raydium CLMM/CPMM classification is based on configured program IDs and account layouts, not the generic `poolType=all` label. Dynamic-fee CLMM pools are no longer excluded.

### Devnet

Set `SOLANA_CLUSTER=devnet`. Devnet inventory is discovered directly from filtered `getProgramAccounts` calls and decoded on-chain:
- Meteora LbPair discriminator + exact account data size
- Raydium devnet CLMM program ID + CLMM discriminator/data size
- Raydium devnet CPMM program ID + CPMM discriminator/data size
- Kamino devnet program ID + Reserve discriminator/data size

This deliberately avoids treating Meteora's devnet Data API response as authoritative: an initial probe returned rows whose addresses did not validate as DLMM-owned accounts on devnet. All inventory must pass on-chain owner/layout validation.

The public Devnet RPC may throttle or disable program-account scans. Configure a dedicated Devnet RPC in `DEVNET_RPC_HTTP_URL` and failover endpoints in `DEVNET_RPC_HTTP_FALLBACK_URLS` when needed. The program IDs are defined as constants in the scanner and should be checked against the official protocol repositories before changing them.

## Dynamic-fee Raydium CLMM

The adapter decodes the 80-byte pool-local DynamicFeeInfo:
- filter and decay periods
- reduction factor
- dynamic fee control
- maximum volatility accumulator
- reference tick-spacing index
- volatility reference and accumulator
- last update timestamp

At quote start it applies the same filter/decay reference update using the snapshot Clock timestamp. It follows Raydium's on-chain and SDK V2 strict comparisons: elapsed time < filter_period leaves the reference untouched; filter_period <= elapsed time < decay_period applies the reduction factor; elapsed time >= decay_period resets the reference to zero. The swap walk then recalculates the dynamic fee at each tick-spacing boundary, updates the volatility accumulator, and caps the total fee rate at Raydium's maximum. It does not approximate the dynamic fee with a fixed surcharge.

Regression tests cover equality at both time boundaries, the decay interval, the reset interval, quadratic fee growth, the 10% cap, and dynamic-vs-static quote behavior.

The quote is fail-closed for malformed dynamic-fee state, missing tick arrays/bitmap extensions, limit-order ticks, disabled pools, and unsupported Token-2022 transfer hooks.

Reference implementation: https://github.com/raydium-io/raydium-clmm (pool fee state and swap instruction).

## Same-slot quote snapshots above 100 accounts

Solana `getMultipleAccounts` accepts at most 100 accounts per request. A route can require more than 100 dependencies (pool, vaults, mints, DLMM bin arrays, CLMM tick arrays, bitmap extensions, observations, reserve state, and Clock).

The scanner now:
1. Deduplicates and sorts the required account keys.
2. Splits them into batches of at most 99 route accounts plus the Clock sysvar.
3. Fetches batches concurrently from the same RPC endpoint.
4. Requires every response to report the exact same `context.slot`.
5. Requires the Clock sysvar to be present and consistent across batches.
6. Retries slot drift up to three times per provider and fails closed if a coherent snapshot cannot be obtained.

It never combines different context slots. `minContextSlot` alone is not treated as proof of a shared bank snapshot. A same-slot quote snapshot does not guarantee the transaction will land in that slot.

Reference: https://solana.com/docs/rpc/http/getmultipleaccounts

## Persistent WebSocket-driven service

`SCAN_WATCH_SECONDS=0` enables indefinite service mode. A positive value remains useful for bounded smoke tests.

- WebSocket notifications are change triggers, not quote snapshots.
- The Clock sysvar is subscribed so a Devnet smoke test can verify account notifications even when the discovered route set is empty.
- Dirty routes are coalesced and only affected routes are re-quoted.
- Every route's dependency set is subscribed; there is no application-wide 400-account cap.
- Subscriptions are sharded across independent WebSocket connections. Default shard size is 100 accounts and can be changed with `SCAN_WS_SHARD_SIZE`. Provider-specific subscription/connection quotas still apply.
- Newly selected DLMM bins and CLMM tick arrays are subscribed as they are discovered.
- Reconnect triggers a reconciliation of all tracked routes because PubSub does not replay missed account history.
- Inventory is refreshed every `SCAN_RESCAN_SECONDS` (default 300) and newly discovered routes are registered incrementally.
- Initial route evaluations, route re-evaluations, inventory refreshes, and heartbeats are emitted as structured JSON lines on stdout; systemd captures them in journald.
- SCAN_DEVNET_SMOKE_ONLY=1 exercises a coherent RPC Clock snapshot and requires at least two distinct Clock-account notification slots from WebSocket. This separates RPC/WS connectivity validation from test-pool availability.

References:
- https://solana.com/docs/rpc/websocket/accountsubscribe
- https://solana.com/docs/rpc/websocket/slotsubscribe

## Exact sizing and candidate coverage

All discovered pools are grouped by unordered mint pair. Every supported cross-DEX pair and both directions are considered; the old 16-pools-per-pair and 512-route truncations have been removed. Exact quotes are attempted for all discovered candidates by default. Set `SCAN_MAX_EXACT_ROUTES` to a positive integer only when deliberately applying an operator workload budget; zero/unset means all.

This can be expensive on a very large mainnet inventory. For production use, shard scanner instances by mint-pair range or DEX universe rather than silently dropping routes.

## Simulation gate

A positive candidate with complete modeled costs can be simulated when:
- `SCAN_SIMULATE=1`
- `SCAN_SIMULATION_PAYER` is a funded Devnet public key
- The payer and both loan/mid associated token accounts already exist
- The required cost inputs are explicitly configured

The scanner composes the flash-loan + two-swap v1 message, applies the configured slippage bound, and calls `simulateTransaction` with `sigVerify=false` and `replaceRecentBlockhash=true`. It records simulation error, logs, compute units, message size, and `transaction_submitted=false`.

It does not create token accounts implicitly, sign the message, or submit it. If payer/ATAs are missing, simulation fails closed. A successful simulation is still not an execution authorization; executor risk checks, fee calculation, Jito auction/landing, and explicit operator approval remain separate gates.

Reference: https://solana.com/docs/rpc/http/simulatetransaction

## Profit and cost semantics

DEX and Token-2022 fees already reflected in quote output are not subtracted twice. Kamino repayment/fee and configured lamport costs are applied by the strategy cost ledger.

Explicitly configure:
- `SCAN_BASE_FEE_LAMPORTS`
- `SCAN_PRIORITY_FEE_LAMPORTS`
- `SCAN_JITO_TIP_LAMPORTS`

Costs must also be convertible into the loan-mint denomination. If any input or conversion is missing, `net_profit_raw` is null and `profit_after_modeled_costs_raw` is only an estimate. A fully costed positive candidate is labelled `positive_candidate_requires_simulation` until the simulation gate passes.

## Run locally

Mainnet inventory bootstrap:
```powershell
.\apps\bot\scripts\scan_multi.ps1
```

The bootstrap script defaults to unlimited Meteora/Raydium pagination (MaxPages=0), all exact routes (MaxExactRoutes=0), and a 30-second WebSocket watch. Set a positive MaxPages or MaxExactRoutes only as an explicit operator workload limit.

Devnet RPC + live account-notification smoke (does not require an active pool or wallet):
```powershell
.\apps\bot\scripts\scan_multi_devnet_smoke.ps1
```

Full bounded Devnet inventory/route scan (requires at least one supported pool and a Kamino reserve):
```powershell
$env:SOLANA_CLUSTER = "devnet"
$env:SCAN_DEVNET_SMOKE_ONLY = "0"
$env:SCAN_WATCH_SECONDS = "30"
cargo run --locked -p bot --bin scan_multi
```

Persistent Devnet service:
```bash
cargo build --release --locked -p bot --bin scan_multi
sudo deploy/vps/install-binary.sh
# The installer creates the example env file if it does not already exist.
# Edit /etc/solana-hft/scanner.devnet.env, then:
sudo systemctl enable --now solana-hft-scanner-devnet
journalctl -u solana-hft-scanner-devnet -f
```

The install script installs the unit but does not enable or start it. The Devnet env file is read-only by default; simulation remains disabled until a funded Devnet test wallet and its token accounts are deliberately configured.

## Validation and known gates

- Unit tests cover dynamic-fee decoding, fee-rate growth/capping, filter/decay windows, and dynamic-vs-static quote behavior.
- Snapshot batching tests verify the 100-account per-request limit and complete key coverage across multiple batches.
- The full live Devnet run, live account-notification observation, and real route simulation must be recorded separately; local unit tests do not prove provider connectivity or Devnet liquidity.
- Dynamic-fee math has been ported against Raydium's on-chain implementation; differential testing against SDK/on-chain quote vectors remains a release gate.
- Dynamic-fee support does not imply every Raydium CLMM feature is supported: limit-order ticks and unsupported transfer hooks still reject.
- The scanner never sends a transaction. Devnet smoke mode is read-only and does not require a keypair.


Dynamic-fee CLMM formula reference: Raydium SDK V2 source revision 44d856ae7cfd2a25fa3b62724a564502978d7589 is recorded in docs/research/source-register.md. Live pool/amount quote parity remains a release gate.
