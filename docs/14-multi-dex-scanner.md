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

The bot bootstrap does **not** use the Mainnet venue-API inventory fallback on Devnet, Testnet, or Localnet. It fails closed unless an inventory file is tagged with the exact configured network in coverage.cluster. Mainnet API-generated inventories are tagged mainnet-beta; scanner exports produced from on-chain discovery are tagged with the cluster queried by that scan. Existing inventory files without coverage.cluster must be regenerated. Never copy a Mainnet inventory into a Devnet run, even when individual pool addresses happen to exist on both clusters.

For a bounded diagnostic run when the configured Devnet provider does not answer `getProgramAccounts`, an explicit `SCAN_INVENTORY_FILE` may seed candidate discovery from a previously captured on-chain inventory. The scanner accepts it only when its manifest says `complete=true`, its source is `devnet-onchain-program-account-discovery`, and its `generated_at_unix_seconds` age is within `SCAN_DEVNET_INVENTORY_MAX_AGE_SECS` (default 21,600 seconds; hard cap 86,400). In this mode `inventory_coverage.complete=false` is reported because a fresh full program-account scan was not performed. Each exact quote still fetches and validates the current pool, vault, mint, bin/tick and reserve dependencies against a live same-slot RPC snapshot. A cached inventory is never re-exported with a refreshed timestamp. This is a diagnostic fallback, not a replacement for current full discovery.

For an explicitly bounded Mainnet experiment, set `SCAN_INVENTORY_MODE=targeted` and point `SCAN_INVENTORY_FILE` at a JSON inventory containing `pools` and `reserves` arrays. Unlike Devnet cache mode, this path does not require a full-inventory manifest because it intentionally represents only the selected candidate universe. It rejects malformed, unsupported, or duplicate pool/reserve rows instead of silently dropping them; reports `inventory_coverage.complete=false` and `full_live_program_discovery_performed=false`; skips all Mainnet `getProgramAccounts` discovery and periodic full-inventory refresh; and still performs fresh on-chain account hydration, Kamino reserve decoding, same-slot exact quotes, and normal cost/impact guards. Use this for targeted testing, not as evidence of market-wide coverage. The default `SCAN_INVENTORY_MODE=full` preserves exhaustive on-chain discovery.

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

The quote is fail-closed for malformed dynamic-fee state, missing tick arrays/bitmap extensions, limit-order ticks, disabled pools, and active Token-2022 transfer hooks (fully revoked hooks are inert). A stored CLMM observation account is accepted when it is program-owned and its `pool_id` matches the pool, even if that key is not the canonical observation PDA.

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

- WebSocket notifications are change triggers, not quote snapshots. `pool_a_ws_slot` / `pool_b_ws_slot` contain only the last actual `accountNotification` slot observed in the current connection epoch; they remain `null` until that pool account emits an update.
- `quote_snapshot_slot` is separate: it is the confirmed HTTP `getMultipleAccounts` context used for the exact quote. The per-pool quote snapshot slot fields are populated only when `quote_snapshot_accounts_same_slot=true`.
- `pool_accounts_same_slot` compares observed WebSocket update slots only. It is `null` (and `pool_ws_slot_comparison="unknown"`) when either pool has not emitted an update, rather than reporting `false` for missing evidence. A disconnect clears prior WebSocket update slots so pre-gap observations are not compared with post-reconnect updates.
- `ws_subscription_coverage_complete` means all route dependency keys have acknowledged subscriptions; it does **not** mean every account has emitted a notification. `ws_monitor_coverage_complete` remains as a backward-compatible alias.
- An `accountSubscribe` acknowledgement confirms only that the provider accepted the subscription. It does not prove an initial payload or a state change occurred. The role counters count received account payloads only; a zero count in a bounded watch is reported as no update observed, not silently treated as a successful update.
- The Clock sysvar is subscribed so a Devnet smoke test can verify account notifications even when the discovered route set is empty. Its `accountNotification` events are counted separately as `ws_clock_account_notifications`; they are not pool/dependency updates and are distinct from `slotSubscribe` heartbeats.
- Dirty routes are coalesced and only affected routes are re-quoted. Routes dirtied by a live WebSocket account update are quoted before older dirty routes. When the per-tick budget is greater than 1 and both classes are waiting, one slot stays on the deterministic round-robin cursor so older route indexes are not starved. Reconnect reconciliation stays on the round-robin path.
- Every route's dependency set is subscribed; there is no application-wide 400-account cap.
- Subscriptions are sharded across independent WebSocket connections. Default shard size is 100 accounts and can be changed with `SCAN_WS_SHARD_SIZE`. Provider-specific subscription/connection quotas still apply.
- Newly selected DLMM bins and CLMM tick arrays are subscribed as they are discovered. WebSocket notification telemetry classifies actual account payloads by owner and layout into pool state, SPL/Token-2022 vault, Meteora BinArray, Raydium CLMM TickArray, and other dependency counts. Both total notifications and unique accounts with updates are reported; a subscription ACK alone is never counted as an account update.
- Reconnect triggers a reconciliation of all tracked routes because PubSub does not replay missed account history.
- Inventory is refreshed every `SCAN_RESCAN_SECONDS` (default 300) and newly discovered routes are registered incrementally.
- Unified route-queue evaluations, WebSocket-triggered refreshes, inventory refreshes, and heartbeats are emitted as structured JSON lines on stdout; systemd captures them in journald.
- The final scanner summary includes `discovery_funnel`, which counts near-miss routes below the profit floor separately from routes that still need simulation.
- SCAN_DEVNET_SMOKE_ONLY=1 exercises a coherent RPC Clock snapshot and requires distinct Clock-account notification slots from WebSocket. This separates RPC/WS connectivity validation from test-pool availability; it does not prove that a real Pool/Vault/BinArray/TickArray emitted an update.

References:
- https://solana.com/docs/rpc/websocket/accountsubscribe
- https://solana.com/docs/rpc/websocket/slotsubscribe

## Exact sizing and candidate coverage

All discovered pools are grouped by unordered mint pair. Every supported cross-DEX pair and both directions are considered; the old 16-pools-per-pair and 512-route truncations have been removed. The candidate universe is ordered round-robin across directional DEX-pair buckets, then routes with a stronger weaker-leg liquidity proxy are considered first. For vault-backed inventory, the per-pool rank uses the smaller of the two raw vault balances (the bottleneck side), not their sum; this comparison is only meaningful within the same mint pair and is an ordering hint, never USD TVL or profitability evidence. Every scheduled candidate enters one fair dirty-route queue; first quotes and later refreshes use the same `evaluate_candidate` path. There is no separate startup batch, offline-only selector, or total exact-quote quota. `SCAN_PARALLEL_REEVAL_WORKERS` defaults to 2 and is clamped to 1..=8. The job and result channels are both bounded (two queued items per worker); a slow scanner loop back-pressures workers instead of growing an unbounded result queue. Exact quote workers return results tagged with route revisions, stale results are discarded, and all route-monitor, subscription, and report state is updated serially by the scanner loop. Independent Mainnet/Devnet program-account discovery requests (DLMM, CLMM, CPMM, DAMM v2, Kamino) also run concurrently on scoped blocking workers; a failed venue scan fails the inventory rather than publishing partial results. `SCAN_MAX_ROUTE_CANDIDATES` is the explicit combinatorial candidate-universe cap. This ordering improves DEX coverage but is **not** marginal-price-spread ranking and does not imply profitability.

Each exact loan-size candidate is scored against `MAX_PRICE_IMPACT_BPS` before the optimizer chooses its principal. The conservative built-in and example-environment default is 50 bps / 0.5%. This is an executable-depth gate rather than a TVL proxy: every hop must provide a measured price impact at the candidate's actual input size, and any candidate above the cap (or missing a measurement) receives an unprofitable sentinel score. This prevents a shallow pool from winning merely because its vault balances or nominal TVL look large. The cap can be raised deliberately, but doing so increases tolerated execution impact. A smaller in-cap profitable size can still win when a larger size breaches the bound. The final selected plan is checked again before scanner simulation. A route is classified as `price_impact_rejected` only when the selected plan still breaches the cap, and as `price_impact_unknown` when its selected quote is missing impact data. The same cap and unknown-data rejection are enforced again by the two-leg and multi-hop execution RiskGate, so scanner filtering is not the only protection. Raydium CPMM, Raydium CLMM, Meteora DLMM, and Meteora DAMM v2 quotes all populate `price_impact_bps`; a missing measurement still fail-closes admission.

MIN_LOAN_AMOUNT is applied to both exact multi-hop loan sizing and the CU probe. It is read from the environment (overriding the strategy.min_loan_amount value in CONFIG_PATH) and is expressed in raw units of the borrowed token mint, not USD or SOL. It must be at least 2 raw units for the Kamino kLend minimum origination fee and must not exceed the reserve's current available liquidity.

Exact multi-hop loan sizing is bounded by SCAN_MAX_LOAN_SIZE_EVALUATIONS (default 2048, accepted range 64..=2048). When hydrated protocol curve profiles cover the feasible domain, the optimizer adds the proven continuous segmented-curve maximizer as an exact-quote seed, then evaluates the bounded depth/boundary candidate set, applies segment-guarded integer Golden Section refinement until the reserved budget or interval is exhausted, and selects the candidate with the highest exact net profit after all modeled costs and candidate-specific Jito tip. This proves the continuous curve maximum only; integer quote rounding means it is not a proof of the global optimum over every integer raw amount. The report now includes the analytical seed, continuous-model proof flag, exact-quote evaluation budget, and whether that budget was exhausted. The execution engine has a separate `OPTIMIZER_CANDIDATES` principal-search budget; the current `.env` sets it to 2048 for both two-pool and multi-hop execution. Landing probability is retained for admission and route ranking, not as a replacement sizing objective. Route construction is separately bounded by SCAN_MAX_CYCLES_PER_RESERVE, SCAN_MAX_ROUTE_CANDIDATES, and SCAN_MAX_ROUTE_HOPS. Keep these independent limits explicit: raising route breadth multiplies quote work, while raising the loan-size budget multiplies work per selected route. The scanner may record the least-bad measured plan, but `profitable_loan_amount_available` remains false unless modeled net profit is strictly positive and meets the configured profit floor.

The Mainnet bootstrap inventory records API pagination coverage independently for Meteora DLMM, Meteora DAMM v2, and Raydium concentrated/standard pools, and tags the snapshot with coverage.cluster=mainnet-beta. inventory_coverage.complete=false means at least one source page set was capped or unavailable. The bot bootstrap rejects legacy/manual inventory files without coverage.cluster and rejects any file whose cluster tag differs from SOLANA_CLUSTER; regenerate those files from the configured network before startup. The script defaults MaxPages=0 (all reported pages); a positive value is an explicit bounded sample.

The loan-size objective remains `argmax(net_profit_after_swap_fees_flash_fee_priority_fee_jito_tip)` over exact-quote candidates. The wide-domain proposal grid is multiplicative, not a raw-unit walk (`1, 2, 3, ...`); verified continuous segments may use bounded integer Golden Section refinement only while their bin/tick signature remains stable. A global ternary search is intentionally not used: DLMM bin transitions, CLMM tick crossings, fee rounding, and liquidity exhaustion can make the exact objective non-unimodal. Every selected size is re-quoted and must clear the positive net-profit floor.

## Simulation gate

A positive candidate with complete modeled costs can be simulated when:
- `SCAN_SIMULATE=1`
- `SCAN_SIMULATION_PAYER` is a funded Devnet public key
- The payer, the loan ATA, and (for >2-hop routes) every intermediate ATA already exist
- The required cost inputs are explicitly configured

The scanner composes the flash-loan + N-swap v1 message (2-hop
`compose_flash_arb`, or `compose_multi_hop_flash_arb` for 3..=6-hop routes with
engine-identical per-hop min-out floors), applies the configured slippage
bound, and calls `simulateTransaction` with `sigVerify=false` and
`replaceRecentBlockhash=true`. It records simulation error, logs, compute
units, message size, and `transaction_submitted=false`. When the RPC provider
supports the `simulateTransaction.accounts` response option, it also returns
the loan ATA's simulated post-state. The scanner compares the selected loan
ATA's pre-simulation and post-simulation raw token balances in
`loan_ata_balance_reconciliation`; if the provider rejects account return,
the ordinary simulation result is retained and reconciliation is marked
unavailable rather than turning a successful simulation into a failure.

It does not create token accounts implicitly, sign the message, or submit it. If payer/ATAs are missing, simulation fails closed. A successful simulation is still not an execution authorization; executor risk checks, fee calculation, Jito auction/landing, and explicit operator approval remain separate gates.

Reference: https://solana.com/docs/rpc/http/simulatetransaction

## Profit and cost semantics

DEX and Token-2022 fees already reflected in quote output are not subtracted twice. Kamino repayment/fee and transaction lamport costs are applied once through the strategy cost ledger.

The optional `loan_ata_balance_reconciliation` compares the simulated change
in the borrow-mint ATA with the optimizer's `net_profit_raw`. They are not
expected to be identical: the ATA delta reflects the on-chain reserve fee
actually charged and does not pay the wallet's base/priority transaction fee
from the token account; the modeled net also subtracts external lamport costs
and may apply the configured conservative Kamino minimum-fee floor even when
the current reserve's on-chain flash-loan fee is lower. The report therefore
retains the gross profit, total repayment, modeled flash-loan fee, on-chain
`flash_loan_fee_sf`, external costs, and the reconciliation delta separately.
A successful balance reconciliation is evidence about that simulated state
only, not a realized balance change or a live-trading authorization.

- SCAN_BASE_FEE_LAMPORTS is an explicit base-fee input.
- Unless SCAN_PRIORITY_FEE_LAMPORTS is positive (fixed override), the scanner samples getRecentPrioritizationFees for the route's writable pool accounts. PRIORITY_FEE_PERCENTILE_BPS selects the nearest-rank percentile (default 7500); COMPUTE_UNIT_LIMIT converts micro-lamports/CU to total lamports; MAX_COMPUTE_UNIT_PRICE and MAX_PRIORITY_FEE_LAMPORTS cap the conservative fallback. PRIORITY_FEE_REFRESH_MS caches both successful samples and short-lived RPC failures so repeated route updates do not hammer a failed endpoint. The report records source, sample count and percentile.
- JITO_BUNDLE_ENABLED=false means no Jito tip is part of the route's policy. A non-zero SCAN_JITO_TIP_LAMPORTS is rejected while bundles are disabled, because the execution engine would not pay that tip. When bundles are enabled, configure JITO_TIP_PROFIT_BPS to derive the tip from gross profit in lamports, capped by MAX_TIP_LAMPORTS; positive dynamic tips respect MIN_BUNDLE_TIP_LAMPORTS. SCAN_JITO_TIP_LAMPORTS>0 is a fixed override only when bundle mode is enabled. Dynamic tips are fed back into Bellman sizing for a bounded convergence pass; a non-converged tip makes the quote incomplete.

The scanner's SCAN_PRIORITY_FEE_LAMPORTS=0 and SCAN_JITO_TIP_LAMPORTS=0 values therefore mean "use the configured dynamic policy", not zero fees by assumption.

For a WSOL loan mint, lamport valuation is exactly 1/1. For a non-WSOL mint such as USDC, Kamino WSOL and loan-reserve market prices are combined with the loan mint's raw decimals: raw_per_lamport = SOL_price * 10^loan_decimals / (loan_price * 10^9). Both reserve prices must be present and fresh in the coherent quote snapshot. If the Kamino prices are stale/unavailable and the route's intermediate mint is WSOL, the scanner can fall back to a conservative route-derived WSOL bridge; otherwise valuation fails closed. A manual LOAN_MINT_RAW_PER_LAMPORT ratio is scoped to exactly one LOAN_MINT_RAW_PER_LAMPORT_MINT.

When required inputs or conversion are missing, net_profit_raw is null and profit_after_modeled_costs_raw is only an estimate. A fully costed positive candidate remains positive_candidate_requires_simulation until the simulation gate passes. Fee source, percentile, Jito policy/convergence, valuation fallback and Bellman budget are emitted in fee_and_optimizer_diagnostics.

## Run locally

Mainnet inventory bootstrap:
```powershell
.\apps\bot\scripts\scan_multi.ps1
```

The bootstrap script defaults to unlimited Meteora/Raydium pagination (MaxPages=0) and a 30-second WebSocket watch. There is no exact-quote route quota; use `SCAN_MAX_ROUTE_CANDIDATES` only when a deliberate bound on combinatorial route generation is required.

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
- Dynamic-fee support does not imply every Raydium CLMM feature is supported: limit-order ticks and active transfer hooks still reject; fully revoked hooks are treated as inert.
- The scanner never sends a transaction. Devnet smoke mode is read-only and does not require a keypair.


Dynamic-fee CLMM formula reference: Raydium SDK V2 source revision 44d856ae7cfd2a25fa3b62724a564502978d7589 is recorded in docs/research/source-register.md. Live pool/amount quote parity remains a release gate.

Sizing safety: the configured per-hop price-impact cap is applied to every exact-quote candidate before optimizer ranking, in both scanner selection and executor re-sizing. Candidates with missing impact measurements fail closed; smaller candidates remain eligible. The final risk admission check stays in place as a second guard.
