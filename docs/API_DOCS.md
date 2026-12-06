# API_DOCS — Interfaces, Schemas & Error Codes

> **Status:** Phase 1 artifact — awaiting approval. This system is an internal Rust workspace, not a public HTTP service. "API" here = (1) external services consumed, (2) the internal standardized result contract, (3) the config/env schema, (4) the error-code catalog (from `crates/arb-errors`), (5) the metrics endpoint. Auto-sync whenever an interface/payload/error changes.

---

## 1. Standardized Operation Result (internal contract)

Every service/function returns a predictable shape (ADR-0011):

```jsonc
{
  "success": boolean,      // true on success
  "message": string,       // clear, descriptive; safe (no secrets)
  "data": any,             // optional payload on success
  "errorCode": string      // optional; present on failure (see §4)
}
```
- Success ⇒ `success:true` + descriptive `message` (+`data`).
- Failure ⇒ `success:false` + safe `message` + `errorCode`; never panic the process.

---

## 2. External Services Consumed

### 2.1 Solana JSON-RPC (HTTP) — via `hft-rpc` (unified)
| Method | Use | Notes |
|---|---|---|
| `getLatestBlockhash` | blockhash for tx build | cached per slot (B1) |
| `simulateTransaction` | CU + failure pre-check | single simulator (P1) |
| `sendTransaction` | direct submit (non-Jito) | idempotency via journal |
| `getTransaction` (finalized) | settlement reconcile | finalized commitment only |
| `getAccountInfo` / `getMultipleAccounts` | bootstrap/recovery | batched |
| `getRecentPrioritizationFees` | tip/fee signal | cached (B15) |
| `getSlot` / `getBlockHeight` | slot/clock | prefer stream (B1) |

Providers (aliases in `.env.example`): primary + ordered fallbacks (Alchemy/Helius/Shyft/OnFinality). Devnet resolution never mixes mainnet fallbacks.

### 2.2 Solana WebSocket PubSub — `hft-market`
Subscriptions: `accountSubscribe`, `accountNotification` (batch), `slotSubscribe`, `programSubscribe` (logs), `Connected/Disconnected`. Bounded delivery (capacity 16384); backpressure by policy.

### 2.3 Yellowstone / Geyser gRPC (optional) — `hft-market`
Low-latency account stream with write-version for dedupe/coherence. Config: `GRPC_ENDPOINT`, `GRPC_TOKEN`.

### 2.4 Jito — `hft-submit`
- Block Engine JSON-RPC (`mainnet.block-engine.jito.wtf`): `sendBundle` (≤1,232 B), `getBundleStatuses`, `getTipAccounts`.
- BAM DBI for v1 bundles 1,233–4,096 B.
- `jitodontfront` sandwich protection.

### 2.5 Protocol programs (read/decode/instruction) — `hft-protocols`
Meteora DLMM `LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo`; DAMM v2 `cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG`; Raydium CPMM `CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C`; CLMM `CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK`; Kamino kLend `KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD`; SPL Token/Token-2022/Memo.

---

## 3. Configuration Schema (env → `arb-config`)

Precedence: Default → JSON (`--config`/`CONFIG_PATH`) → `CONFIG_PROFILE` preset → env overrides. Strict mode (`CONFIG_STRICT=true`) rejects unknown managed keys. Caps accept `UNLIMITED` or an integer; ambiguous `0` is rejected (ADR-0006). Full key list: `.env.example`.

Key groups: Runtime governance (`APP_MODE`, `SOLANA_CLUSTER`, `CONFIG_*`), RPC/WS (`*_RPC_*`, `*_WS_*`, `GRPC_*`), discovery (`SCAN_*`, `DISCOVERY_*`), risk caps (`max_priority_fee_lamports`, `max_tip_lamports`, `max_slippage_bps`, `max_notional_raw`, `max_daily_loss_lamports`, `max_trades_per_minute`), coherence (`max_slot_skew`, `max_staleness_slots`), DLMM (`max_bin_arrays_per_swap`, `quote_bin_arrays_take`), Kamino (`borrow_liquidity_utilization_bps`), Jito (`JITO_*`), kill switch (`KILL_SWITCH_*`), metrics (`METRICS_BIND`).

---

## 4. Error Code Catalog (`crates/arb-errors`)

Top-level `ArbError` wraps a category; `errorCode` = `CATEGORY:VARIANT`.

| Category | Variants (code `CATEGORY:VARIANT`) |
|---|---|
| `Math` | `AddOverflow`, `SubUnderflow`, `MulOverflow`, `DivByZero`, `NotU64`, `BorrowTooSmall`, `InvalidFixedOperand` |
| `Config` | `MissingField`, `InvalidValue`, `LiveSubmitForbidden`, `LiveModeIncomplete`, `MainnetSafetyViolated`, `StrictUnknownEnv` |
| `Decode` | `TooShort`, `Discriminator`, `Owner`, `UnsupportedVersion`, `Malformed` |
| `Snapshot` | `SnapshotRejection` (coherence) |
| `State` | `MissingSnapshot`, `ForkDetected`, `Uncertain`, `Incoherent` |
| `Ingestion` | `ChannelClosed`, `MalformedUpdate`, `Backpressure` |
| `Provider` | `Transport`, `Unhealthy`, `NoProvider` |
| `Protocol` / `Routing` / `Optimizer` / `Executor` | free-form `String` message |
| `FlashLoan` | `Disabled`, `InsufficientLiquidity`, `RepaymentImpossible`, `IndexNotFrozen`, `Decode` |
| `Transaction` | `TooManyAccounts`, `TooLarge`, `ComputeBudget`, `Blockhash`, `InvalidBorrowIndex`, `Compile` |
| `Simulation` | `Failed`, `ComputeUnits`, `LogRejected`, `Unavailable` |
| `Risk` (rejection) | `KillSwitch`, `NetProfitBelowThreshold`, `NotionalCap`, `StaleState`, `IncoherentState`, `MissingAccount`, `UnknownFeeInput`, `TransactionConstraints`, `LandingWindow`, `MintNotAllowed`, `PoolNotAllowed`, `BinArrayBound`, `PriorityFeeCap`, `DailyLossLimit`, `TradeRateLimit`, `Reconciliation`, `Integrity`, `ParityUnproven`, `PoolState`, `OracleStale`, `OracleConfidence`, `PoolExposureLimit`, `SignerPolicyViolation` |
| `Io` / `Json` | wrapped `std::io::Error` / `serde_json::Error` |

**Reject-by-default mapping:** unknown fee input → `Risk:UnknownFeeInput`; quote mismatch → `Risk:ParityUnproven`; stale/incoherent snapshot → `State:*` / `Risk:StaleState|IncoherentState`; uncertainty → `State:Uncertain` (halt).

---

## 5. Metrics Endpoint (optional, Prometheus)

`METRICS_BIND` exposes `/metrics` (`apps/bot/src/metrics_server.rs` → `hft-obs`). Planned series (Phase 7): `settlement_residual_lamports`, `estimate_vs_actual_fee_*`, `duplicate_send_total` (target 0), `provider_recovery_seconds`, `event_to_send_p99_ms`, `kill_switch_engaged`, `loop_eval_duration_ms`.

---

## 6. Standardized Logging Contract

`[INFO/START]` action + timestamp + sanitized params → `[SUCCESS]` action + duration_ms + summary → `[ERROR]` action + errorCode + stack + sanitized context. Masked keys: `password, token, secret, apiKey, authorization, creditCard, ssn` ⇒ `***REDACTED***`. Implemented via `tracing` (structured).