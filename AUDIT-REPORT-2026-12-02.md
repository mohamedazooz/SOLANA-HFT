# SOLANA-HFT — Engineering Audit
**Audit date:** 2026-12-02  
**Reviewed ref:** `main` / `32e8be9521d9a7d343d4e48ed5393f02cdeecea6`  
**Local review branch:** `audit/deep-review-2026-12-02`  
**Scope:** Rust workspace, Solana ingestion/state, DEX math/adapters, flash-loan path, transaction-v1 assembly, execution/reconciliation, tests and CI.

## Executive assessment

The repository has a well-separated research/shadow architecture for atomic two-pool arbitrage: WebSocket account updates feed immutable snapshots; protocol adapters quote against a coherent view; a sizing engine searches candidate loan amounts; Kamino borrow, two DEX swaps and repay are assembled into one Solana transaction; simulation, risk checks and finalized reconciliation follow.

**This is not certified for live mainnet trading.** The current bot explicitly aborts when policy resolves to `LiveSubmit`, citing outstanding CI, non-WSOL valuation, Token-2022 differential tests and a 24-hour shadow soak. The signing path exists, but it is not reachable through normal startup configuration in this revision. This is an appropriate protective gate.

The audit covered the workspace layout (16 packages and 50 Rust source files), root policies/docs, and core source paths for ingestion, state, strategy, four DEX adapters, Kamino, transaction composition and executor reconciliation. This is a deep static review of critical paths, not a formal proof or a guarantee that every line/feature has been exhaustively verified against a live cluster.

## Verified actions and limitations

- Created an isolated Git worktree from the latest fetched `origin/main`; did not modify the existing local branch or `main`.
- `cargo fmt --all -- --check`: passed, including after the local expected-value patch.
- `cargo test --locked -p arb-math`: passed (24 tests).
- GitHub Actions Rust CI for the audited main commit: successful — https://github.com/mohamedazooz/SOLANA-HFT/actions/runs/46882746856
- Local `cargo check --workspace --all-targets --locked` and the selected protocol/strategy test group could not complete. The Windows build reached `openssl-sys` and failed while building vendored OpenSSL because the available Git-for-Windows Perl installation lacks required modules. A Windows OpenSSL DLL installation has no development headers/import libraries. WSL Ubuntu 24.04 has Perl but no Rust/Cargo or pkg-config installed. No operating-system packages/toolchains were installed as part of this review.
- No mainnet/devnet RPC, wallet, Jito credentials, transaction submission, simulation against live pools, performance soak or deployment was performed.

## System architecture

```mermaid
flowchart TD
  subgraph Ingestion["Data ingestion"]
    WS["Solana WebSocket PubSub<br/>accountSubscribe / slotSubscribe"]
    HTTP["HTTP RPC<br/>bootstrap / Clock / blockhash / accounts"]
    WS --> ING["arb-ingestion<br/>decode + provider provenance"]
    HTTP --> ING
  end
  ING --> STORE["arb-state<br/>AccountStore + immutable snapshots"]
  STORE --> VIEW["SnapshotView<br/>slot coherence / freshness / provenance"]
  subgraph Protocols["Protocol adapters (pure; no network I/O)"]
    K["Kamino kLend<br/>flash-loan terms + borrow/repay"]
    M["Meteora DLMM<br/>official commons quote"]
    D["Meteora DAMM v2<br/>ported fee/curve math"]
    C["Raydium CPMM<br/>constant-product"]
    L["Raydium CLMM<br/>tick / bitmap traversal"]
  end
  VIEW --> K
  VIEW --> M
  VIEW --> D
  VIEW --> C
  VIEW --> L
  K --> STRAT["arb-strategy<br/>spread filter + sizing + risk"]
  M --> STRAT
  D --> STRAT
  C --> STRAT
  L --> STRAT
  STRAT --> TX["arb-tx<br/>borrow → swap A → swap B → repay<br/>Transaction v1 sealing"]
  TX --> SIM["RPC simulation"]
  SIM --> GATE["Risk / execution policy"]
  GATE --> SHADOW["Current policy: SimulatedOnly<br/>LiveSubmit is blocked"]
  GATE -. future only after release gates .-> SEND["RPC or Jito bundle dispatch"]
  SEND --> REC["arb-executor<br/>signature finality + journal + PnL reconciliation"]
  REC --> STORE
```

## Runtime flow

```mermaid
flowchart TD
  A["WebSocket account update"] --> B{"Feed healthy and snapshot certain?"}
  B -- No --> C["Mark state uncertain; stop quote evaluation"]
  C --> D["Reconnect + resubscribe"]
  D --> E["Fetch complete tracked snapshot over HTTP"]
  E --> F{"All tracked accounts present?"}
  F -- No --> C
  F -- Yes --> G["Atomically replace store; resume"]
  B -- Yes --> H["Apply per-account update"]
  G --> I["Fetch Clock / blockhash / block height"]
  H --> I
  I --> J["Build coherent SnapshotView"]
  J --> K["Discover required accounts"]
  K --> L["Fetch missing dynamic accounts + subscribe"]
  L --> M["Quote both DEX legs using exact raw units"]
  M --> N["Fee-adjusted marginal spread filter"]
  N --> O{"Potentially profitable?"}
  O -- No --> A
  O -- Yes --> P["Bounded loan-size optimizer"]
  P --> Q["Requote exact integer amounts and fees"]
  Q --> R{"Net profit floor and risk limits pass?"}
  R -- No --> A
  R -- Yes --> S["Build atomic Kamino borrow + two swaps + repay"]
  S --> T["Seal Transaction v1; size and account checks"]
  T --> U["Simulate"]
  U --> V{"Simulation and risk gate pass?"}
  V -- No --> A
  V -- Yes --> W["Current policy returns SimulatedOnly"]
  W --> A
  V -. after separate live release approval .-> X["Sign and submit / Jito"]
  X --> Y["Finalized signature + exact balance reconciliation"]
  Y --> A
```

## Workspace / package responsibility map

| Package / area | Responsibility | Audit focus |
|---|---|---|
| `arb-types` | Slots, token pairs, snapshots, provenance and clock context | raw units, ordering and snapshot invariants |
| `arb-errors` | Typed errors/rejections | fail-closed protocol errors |
| `arb-math` | U256 arithmetic, integer ratios, floor/ceil, sqrt | overflow and rounding |
| `arb-config` | app mode, RPC/WS, strategy, risk and Jito config | live-mode gates and bounds |
| `arb-provider` | provider abstractions and RPC boundary | transport errors and provenance |
| `arb-ingestion` | WebSocket subscriptions, reconnect, event queue | reconnect, queue overflow and resubscription |
| `arb-state` | AccountStore and SnapshotView | coherence, ordering, atomic rebuild |
| `arb-protocol-interface` | DEX / flash-loan traits and quote contracts | adapter boundaries and quote provenance |
| `arb-meteora-dlmm` | Meteora DLMM adapter | commons SDK quote, BinArray/bitmap discovery |
| `arb-damm-v2` | Meteora DAMM v2 port | Q64.64, dynamic/base fee, transfer fees |
| `arb-raydium` | CPMM + CLMM adapters/math | vault accounting, ticks, bitmap, fees |
| `arb-kamino-klend` | Kamino flash-loan adapter | reserve fees, borrow/repay instruction pairing |
| `arb-strategy` | spread filter, sizing, expected value, risk | exact sizing and opportunity ranking |
| `arb-tx` | flash-arb composition and Transaction v1 sealing | account conversion, message size, budget |
| `arb-executor` | simulation, submission intent, journals, finality, PnL | retry/idempotency and reconciliation |
| `apps/bot` | production wiring, event loop, RPC and CLI | cycle latency and operational policy |

## Findings: correctness, runtime and performance

### Verified design strengths

1. **Fail-closed execution mode.** Startup rejects `LiveSubmit` before key loading while required release gates remain outstanding. Simulation mode does not load the configured file keypair.
2. **WebSocket recovery.** Disconnection or consumer-queue overflow makes the feed unhealthy and invalidates local state. Reconnect restores subscriptions, then the bot fetches the complete tracked set over confirmed HTTP and replaces the store before resuming evaluations.
3. **Per-account fork/order checks.** The bot checks slot regression per account rather than incorrectly requiring every account to have the same slot. A regression causes a rebuild.
4. **Protocol adapters are deterministic.** Adapters consume a supplied SnapshotView and do not independently fetch network data. Quotes carry provenance; instruction builders compare quote-time account digests with the state used to construct the instruction.
5. **Integer financial path.** Core calculations use raw token units, checked arithmetic, U256 intermediates and explicit rounding. The 24 passing math tests are useful evidence, but are not a substitute for cross-program quote differential tests.
6. **Execution accounting structure.** Submission intent journaling, bundle/signature correlation, finalized status checks and balance-based PnL reconciliation are present.

### Findings ranked by impact

| Priority | Finding | Impact / disposition |
|---|---|---|
| P0 release gate | Live submission is deliberately blocked in `apps/bot/src/main.rs`. | Correct protection. Do not bypass; finish release evidence first. |
| P1 HFT throughput | Every account update triggers a full synchronous engine cycle. | RPC Clock/blockhash/height, account discovery, sizing and simulation can delay draining the bounded WS queue. Coalesce updates by account and evaluate the newest coherent state in bounded batches. |
| P1 strategy integration | `LandingTracker` is updated after finality, but its measured `probability()` / `global_probability()` are not read in production. `expected_value()` has no production callsite. | The measured landing model is not currently feeding opportunity ranking. Wire it into ranking after warm-up; use conservative prior until enough samples exist. It must remain ranking-only, not an admission shortcut. |
| P1 valuation | Non-WSOL loan-mint valuation is explicitly an outstanding release item. | A raw loan-mint profit cannot safely be compared with lamport-denominated network/priority/tip costs without a fresh, conservative valuation. Require oracle freshness, confidence bounds, and a reject-on-missing rule. |
| P1 Token-2022 | Withheld transfer-fee reconciliation and full extension coverage are not release-certified. | Differentially test epoch-sensitive transfer fees and actual balance deltas; explicitly reject unsupported extensions (including transfer hooks) rather than estimating them. |
| P1 validation | No successful local build/test of the full DEX/strategy group was possible in this Windows environment. | GitHub CI for audited main passed; the new local patch remains uncompiled/test-unverified. Re-run on a clean Linux CI runner after environment is fixed. |
| P2 expected-value rounding | Old negative EV rounded absolute magnitude down and then negated, moving negative EV toward zero (e.g. `-100 * 2/3` became `-66` instead of `-67`). | Patched locally to use `-ceil(abs(x))`, validate `0 <= p_num <= p_den`, and handle `i128::MIN`; regression assertions added. Test run is still blocked by OpenSSL. |
| P2 timestamp semantics | `UnixTimestampNs` is documented as monotonic, but `now_unix_ns()` uses wall-clock SystemTime. | Wall clock can move backwards. Use `Instant` for durations/latency; retain Unix time only for logs/persistence with explicit semantics. |
| P2 ordering model | WS `write_version` is a local receive-order counter, not an on-chain Geyser write version; bootstrap HTTP fetch uses another local version counter. | Do not compare those counters as if they came from the same provider ordering domain. Define an explicit source/order tuple and tie-breaking policy; reject ambiguous same-slot regressions. |
| P2 snapshot atomicity | Account map, head slot, uncertainty flag and live-feed flag are separate synchronized fields. | Current bot mostly serializes apply/rebuild/bundle on its main loop, so no confirmed production race was established. Harden the store API for future concurrent consumers by publishing one revisioned state snapshot under one lock or generation protocol. |
| P2 unused config | `MeteoraConfig.quote_bin_arrays_take` is declared/defaulted but has no runtime read; actual selection uses `risk.max_bin_arrays_per_swap`. | Remove the dead knob or wire it to the adapter with a separately enforced hard cap; avoid configuration that silently does nothing. |
| P2 test layering | `arb-strategy` dev-dependencies pull the Meteora/Kamino SDK and Solana SDK chain, including vendored OpenSSL. | Unit-testing the strategy requires heavyweight protocol builds. Split fast unit tests from an explicit protocol integration-test feature/target. |
| P2 SDK boundary | Solana 2.x SDK types coexist with 3.x/4.x message/transaction/keypair/instruction types. | Intentional bridge is contained in `arb-tx`; protect it with serialization, signature, account-meta and round-trip wire tests. Do not mass-upgrade majors without adapting the boundary. |
| P2 network fee | Transaction cost model uses a 5,000-lamport per-signature base fee constant. | Correct only under the current one-user-signature invariant and fee schedule. Assert required signer count = 1 or query `getFeeForMessage` against final compiled message. |
| P3 documentation | A transaction comment says duplicate account addresses within an instruction are forbidden while later code/tests de-duplicate message keys. | Clarify duplicate AccountMeta semantics vs de-duplicated message account keys. |

### Strategy and integer math

- The single-bin optimizer derives a bounded analytic candidate using exact rational fee-adjusted rates and U256 intermediates, then relies on exact protocol quotes for candidate evaluation. This is a sound pattern: analytic math should generate candidates, not replace the protocol quote.
- Marginal spread filtering treats depth-profile rates as fee-free upper bounds. A rejection is definitive only where the adapter can guarantee the upper-bound property; missing/uncertain depth returns Unknown and proceeds to exact evaluation.
- Keep all financial quantities in token raw units until an explicit conversion boundary. Each mint must carry decimals and token-program identity from the on-chain mint account; never infer decimals from symbols or UI amounts.
- Maintain explicit rounding contracts per protocol: input fee ceiling, protocol-fee split floor, exact output rounding, transfer fee epoch and final min-out rounding. Add tests for 0, 1, max, overflow edges, and exact division boundaries.
- Public fraction/rate structs should use validated constructors or private fields. A caller-created fraction with denominator zero or numerator above denominator can violate assumptions in complement/fee functions. Return typed errors instead of relying on `unwrap`/silent defaults in monetary paths.
- Audit fee aggregation and ledger totals for checked folds, not unchecked summation. Overflow must reject accounting rather than wrap or silently saturate.

### DEX adapter review

| Venue | Current implementation | Important correctness guard / remaining evidence |
|---|---|---|
| Meteora DLMM | Uses pinned official `commons` `quote_exact_in`; validates LbPair, BinArray owner/pool/PDA/index, optional bitmap extension, mint programs and quote/build digests. | Strong approach. Differential fixtures still needed for negative bin IDs, -1/0 boundary, signed array indexing, inline/extension bitmap edge, array cap exhaustion, dynamic fee and Token-2022 epoch fees. TransferHook is explicitly rejected. |
| Meteora DAMM v2 | Ports fee schedulers and curve math with Q64.64/U256 and transfer-fee adjustments. | RateLimiter mode is deliberately rejected because its historical-volume/instruction-sysvar fee cannot be reconstructed from current inputs. Differential-test time-linear, time-exponential, market-cap modes, dynamic fee, max fee versions, fee-on-input/output, and compounding/concentrated classification. |
| Raydium CPMM | Decodes PoolState/AmmConfig, checks vault mint/program, removes accrued protocol/fund/creator fees from effective reserves, and implements directional creator-fee logic. | Differential-test fee split and reserve balances against the current on-chain program/SDK across both directions and Token-2022. |
| Raydium CLMM | Custom tick / Q64.64 math and initialized tick-array traversal with inline/extension bitmap handling; checks status/open time, config, mint/vault owner, observation state. | Dynamic fee pools are currently rejected. Boundary/deep tick traversal and rounding need parity fixtures against Raydium SDK/on-chain simulation. Only the first adjacent tick is exposed as a candidate boundary (conservative). |
| Kamino kLend | Pinned `klend-interface` builds flash borrow and repay instructions; validates reserve status, emergency mode, sentinel-disabled loans, liquidity and quote provenance. | Exclusive fee calculation, no referrer. Tiny loan advisory fee fraction underestimates the min-one-raw-unit fee; exact quote terms must remain authoritative for final sizing and reprice. Test instruction index and borrow/repay pairing in a real transaction simulation. |

Unsupported mechanisms should continue to fail closed. No Orca, Phoenix or OpenBook adapter was found in the current workspace; do not advertise those routes as supported.

## Solana SDK and Transaction v1 compatibility

### Locked dependency picture

| Crate | Lockfile version | Role / note |
|---|---:|---|
| solana-sdk | 2.3.1 | Application types and upstream Anchor/protocol compatibility |
| solana-client | 2.3.13 | HTTP RPC and PubSub |
| solana-pubkey | 2.4.0 plus newer transitive majors | Existing protocol boundary |
| solana-instruction | 2.3.3 and 3.5.1 | Legacy protocol instructions and v1 instruction type |
| solana-message | 4.6.0 | Transaction v1 message |
| solana-transaction | 4.3.0 | Transaction v1 envelope |
| solana-keypair | 3.1.2 | v1 signing boundary |
| solana-system-interface | 1.0.0 | System transfers |
| spl-token / spl-token-2022 | 7.0.0 / 6.0.0 | SPL token and Token-2022 |
| Meteora commons | pinned Git revision 1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1 | DLMM quote and PDA helpers |
| Kamino klend-interface | pinned Git revision 686913ee421e0c5f3dc44c4c8344461ee0e4fb89 | Flash borrow/repay instruction builders |

These are semver constraints resolved by Cargo.lock, not simply the minimum versions in Cargo.toml. The multi-major arrangement is deliberate: protocol SDKs use the 2.x Solana types while arb-tx uses newer message, transaction, keypair and instruction types. Conversion is localized in arb-tx.

**Recommendation:** keep that bridge narrow. Add tests for instruction-meta conversion (signer/writable/order), program IDs, pubkeys, blockhash, required signer count, v1 prefix, wire serialization/deserialization and signature verification. Verify the target cluster's Transaction v1 feature activation and runtime support before relying on live submission. Do not mass-upgrade major SDK versions without adapting this boundary.

### Transaction v1 construction

- The compiled sequence is optional tip transfer, Kamino flash borrow, DEX leg A, DEX leg B, Kamino flash repay. The repay builder receives the correct borrow instruction index, including any preceding tip instruction.
- The compiler enforces a 4,096-byte serialized envelope and bounded inline accounts; this flow does not rely on Address Lookup Tables. The final serialized wire size must remain the authoritative size check.
- Compute-unit limit is bounded to 1..=1,400,000; loaded-account-data limit must be nonzero. Priority fee uses ceiling conversion from micro-lamports/CU to total lamports and a configured cap.
- The base signature fee is modeled as 5,000 lamports/signature. This is only correct under the current one-user-signer invariant and fee schedule. Assert exactly one required signer or obtain the final fee using getFeeForMessage.
- Slippage minima are floored conservatively. The closing leg also enforces repayment, converted external costs and minimum net profit. Keep this on-chain minimum-out protection.
- Simulation occurs before the policy gate. The sender uses skipPreflight=true because explicit simulation should already have run. Any future live path should recheck feed health, state freshness, kill switch and blockhash validity at the final pre-sign/dispatch boundary.
- One comment conflicts with the later account-key de-duplication about duplicate account addresses. Clarify duplicate AccountMeta entries inside an instruction versus unique transaction message keys.

### Jito integration

The dispatcher is wired only when bundle mode is enabled. The strategy removes Jito-only tips when bundle mode is off, avoiding unnecessary SOL cost on direct RPC. The dynamic tip is repriced into the plan; tip-account selection is varied to reduce write-lock contention.

The pending lifecycle correlates bundle ID with the locally extracted signature, then checks direct signature finality and reconciles balances. Bundle status alone is not proof of finalized on-chain success. The application currently composes one arbitrage transaction per bundle, below Jito's documented five-transaction bundle maximum.

Before any live release, test bundle acceptance/rejection, block-engine timeout, aged-out/unavailable bundle status, signature mismatch, duplicate polling, retry idempotency, expired blockhash, tip account rotation and finalized-failure fee reconciliation.

## HFT performance review

1. **Coalesce feed updates.** Running a full optimizer and simulator for every account notification can block draining the bounded WS queue. Drain a bounded batch, keep the newest valid update per account, build one coherent revision and evaluate once. On overflow, keep the existing fail-closed rebuild behavior.
2. **Separate fast and recovery paths.** The WS worker should decode, stamp and publish updates with minimal allocations. HTTP bootstrap, discovery and full reconciliation should not block latency-sensitive feed handling; use an explicit uncertain/generation gate while they run.
3. **Cache decoded state by revision.** Pool state, AMM config, mint extensions, bin arrays and tick arrays are repeatedly decoded while candidates are evaluated. Cache by account key, digest and snapshot revision; invalidate on digest change.
4. **Cache RPC context carefully.** Clock, blockhash and block height should refresh on a defined freshness/validity schedule, not independently for every burst update. Never trade using expired blockhash or stale pool state.
5. **Measure end-to-end latency.** Use monotonic timestamps for WS receipt, snapshot publication, quote, optimizer, instruction composition, simulation, signing and submission. Track p50/p95/p99, queue depth, overflow count, quote age and slot lag.
6. **Use measured landing data.** Connect fee-bucketed LandingTracker probability to expected-value ranking after enough samples. Use a conservative prior while cold; keep admission controlled by the independent risk gate.
7. **Keep queues bounded and observable.** Export queue depth, batch size, per-provider reconnects, last resubscribe, snapshot rebuild duration and event-to-decision latency. Backpressure must invalidate state rather than silently drop data.
8. **Parallelize only immutable work.** Independent pool quote work may be parallelized after SnapshotView immutability and determinism are guaranteed. Preserve deterministic candidate ordering.
9. **Reduce inner-loop allocations.** Reuse prepared quote contexts, pre-allocate bounded maps/vectors, and avoid rebuilding intermediate hash maps in bin/tick loops.
10. **Profile before optimizing.** Add Criterion benchmarks for DLMM bin walks, CLMM tick walks, exact quotes, optimizer candidates, transaction assembly and snapshot cloning. Claim latency gains only with same-machine/provider before-and-after measurements.

## Security and operations

- No tracked keypair or PEM file was found in the repository inventory. Simulation mode does not load the configured file keypair. Preserve the current live-submit block.
- Jito DBI auth uses a secret/redacted config type. Keep provider keys out of logs, examples, telemetry and issue reports. RPC URLs are redacted on startup.
- Use TLS endpoints, bounded timeouts, provider allowlists and separate read/submission credentials where practical. A configured WS fallback is transport failover, not independent consensus.
- Do not enable live submission until quote-to-instruction parity, token-account ownership, mint/token-program identity, flash repay ordering, compute budget, v1 size and exact net-profit minimum-out are proven in controlled tests.
- Keep mainnet notional, daily loss, trade-rate limits, kill switch, durable journals and alerting mandatory. Rehearse crash/restart and reconciliation before any canary.
- The connected Render workspace returned no services. No Render resource or deployment was created or changed.

