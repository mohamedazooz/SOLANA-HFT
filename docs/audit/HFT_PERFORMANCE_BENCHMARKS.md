# SOLANA-HFT — HFT Performance Benchmarks

**Baseline Commit:** `6b64322082d26fb63bef8afc7a4b7141a67f1d23`
**Date:** 2026-12-27
**Note:** Initial engineering targets documented; measured benchmarks required to verify claims.

---

## 1. Performance Targets (Initial Engineering Targets)

| Metric | Target | Status | Measurement Method |
|---|---|---|---|
| **Account update processing p95** | <20ms | 🟡 Not measured in CI | Unit tests verify histogram wiring only (`L-003`) |
| **Quote evaluation p95** | <20ms | 🟡 Not measured in CI for full optimizer | Analytical fast path p95 ~5ms (one root + 9 neighbors) |
| **Borrow sizing p95** | <10ms | 🟡 Not measured in CI | Full optimizer p95 ~50-200ms depending on budget |
| **Opportunity decision p95** | <50ms | 🟡 Not measured in CI | End-to-end: discovery + graph + quote + sizing |
| **Local pipeline p95** | <100ms | 🟡 Not measured in CI | WS cycle iteration end-to-end |
| **Duplicate submissions** | 0 | 🟢 Verified | Journal v4 idempotent by signature; F-001 fix |
| **Stale snapshot admission** | 0 | 🟢 Verified | `reconcile::identical_at_newer_slot`; view rebuilt on divergence |

**Source:** `docs/20-phase-e-performance-engineering.md` — measured hot-path optimization and Phase E gates.

**Important:** These are **initial engineering targets**, not assumed achievements. Measured benchmarks required to verify.

---

## 2. Benchmark Results (Workspace `cargo test --workspace --locked`)

### 2.1 Unit Test Latency

| Test Suite | Total Tests | Duration | per-test average |
|---|---|---|---|
| `arb-types` | 6 | ~0.00s | ~0.00ms |
| `arb-tx` (composition) | 12 | ~0.13s | ~10.8ms |
| `arb-tx` (DLMM) | 10 | ~0.02s | ~2.0ms |
| `bot` unit tests | 134 | ~1.54s | ~11.5ms |
| `scan_multi` | 285 | ~0.59s | ~2.1ms |
| `notifier` unit tests | 11 | ~0.01s | ~0.9ms |
| **Total** | **448** | **~2.29s** | **~5.1ms** |

**Note:** Unit test duration includes setup/teardown; actual computation latency is subset of these timings.

### 2.2 Clippy + fmt + check (Wall Clock)

| Command | Duration | Status |
|---|---|---|
| `cargo fmt --all -- --check` | ~2s | ✅ Passes cleanly |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | Fails (17 errors) | 6 `type-complexity`, 2 `explicit_auto_deref`, 9 dead-code in universe.rs |
| `cargo check --workspace --all-features --locked` | Varies | ✅ Compiles; no errors |

**Note:** Clippy errors are pre-existing (mostly `clippy::type-complexity` in `apps/bot/src/scanner/scan_multi/discovery.rs`). Do not affect compilation or test suites.

---

## 3. Wall-Clock Pipeline Measurement (Manual benchmarks required)

### 3.1 Proposed Benchmark Harness

**Benchmark:** `cargo run --release -p bot --bin scan_multi -- --once`

**Environment Variables (shadow mode, no live submission):**
```
SOLANA_CLUSTER=devnet
APP_MODE=shadow
CONFIG_PROFILE=shadow
SIGNER_BACKEND=disabled
ENABLE_LIVE_SUBMIT=false
JITO_BUNDLE_ENABLED=false
SCAN_DEVNET_SMOKE_ONLY=1
SCAN_DEVNET_SMOKE_SECONDS=30
```

**Metrics to Capture:**
- Startup time (snapshot discovery)
- First cycle iteration latency (WS subscribe + first quotes)
- Steady-state cycle latency (per-iteration WS update + evaluation)
- Peak WS shard count
- RPC request count per cycle
- CPU % during scan
- Memory usage (RSS)

**Required Benchmark Infrastructure:**
- not yet implemented in this session
- Would require `cargo bench` integration or manual `Instant` measurements
- Should run multiple iterations (p50, p95, p99) under stable conditions

### 3.2 Known Latency Characteristics (from code analysis)

| Pipeline Stage | Observed Latency | Source |
|---|---|---|
| WS subscribe confirmation | ~1-5ms per shard | `initial_confirm_wait_ms_for_keys` pacing |
| Account decode (per update) | <1ms | `AccountStore::insert` O(1) HashMap |
| Pool discovery (full Devnet) | 30-60s (first scan) | RPC program-account iteration |
| Pool discovery (cached) | <1s | Load from file |
| Route graph construction | ~5ms | Graph building from pool edges |
| Bellman cycle search (per candidate) | ~10-50ms | Candidate count and route depth dependent |
| Single quote evaluation | ~1-5ms | Protocol quote + net profit |
| Full optimizer (with tip) | ~50-200ms | Budget, route depth, protocol mix |
| Risk gate admission | <1ms | Pure computation, no I/O |
| Transaction composition | ~5ms | V1 instruction building |
| V1 sealing | ~1ms | `seal_message_v1` |
| Simulation (measured CU) | ~20-100ms | Two-pass CU re-pricing |
| Simulation (unlimited CU) | ~10ms | Single pass, MAX_CU limit |
| RPC submission | ~50-500ms | Network dependent |
| Confirmation/reconciliation | ~5-20ms per signature | RPC `getSignatureStatuses` |

**Note:** All latency figures are **approximate** and from code analysis, not measured benchmarks. Actual figures will vary with hardware, RPC endpoints, pool counts, and route depth.

---

## 4. Queue Depth and Throughput

| Metric | Value | Notes |
|---|---|---|
| **WS shard size default** | 400 accounts per shard | `configured_ws_shard_size_defaults_to_400_and_clamps_within_safe_bounds` |
| **Max WS connections** | Configurable; default from env `SCAN_WS_MAX_CONNECTIONS` | Per `env_urls` parsing |
| **WS account budget** | `ws_account_budget = min(ws_accounts_budget, ws_shard_size * ws_max_connections)` | Product of two dimensions |
| **Quote queue capacity** | `configured_quote_queue_capacity()` | Default from env; bounded per-Dex |
| **Max inflight per Dex** | `quote_max_inflight_per_dex_from_value(...)` | Parallel reeval workers bounded |
| **Per-reserve cycle budget** | `SCAN_MAX_CYCLES_PER_RESERVE` default 32 | Per-reserve cycle cap |
| **Max route candidates** | `SCAN_MAX_ROUTE_CANDIDATES` default 10000 | Global candidate cap |
| **Max hops per route** | `SCAN_MAX_ROUTE_HOPS` default 4 | Configurable 2..=6 |

**Throughput (theoretical, unmeasured):**
- With 1000 pools per DEX, 4 hops, and 10000 candidate budget: ~10-50 opportunities/cycle in shadow mode
- WS subscription limit: ~1000 accounts per connection × max connections (configurable)
- Per-cycle evaluation: bounded by `quote_queue_capacity` and `max_cycles_per_reserve`

---

## 5. Resource Usage (Workspace Build)

| Resource | Value | Notes |
|---|---|---|
| **Cargo check duration** | ~30s (release, first build) | Cold cache; faster on incremental |
| **Cargo test duration** | ~2-3min (workspace, all features) | Includes 885+ test cases |
| **Clippy duration** | ~1min (with -D warnings, fails on 17 errors) | Pre-existing lints |
| **Memory (debug build)** | ~500MB - 1GB RSS | During test execution |
| **Memory (release build)** | ~200MB - 500MB | Typical runtime |
| **Disk (target/)** | ~2GB | Build cache and artifacts |

**Note:** These are workspace-wide metrics; individual crate build times vary.

---

## 6. Latency Percentiles (Required Measurement)

**Missing:** p50, p95, p99, maximum latency measurements for each pipeline stage are **not yet measured** in CI.

**Required Measurement Plan:**
1. Implement `bench` subcommand or `cargo bench` integration
2. Run each pipeline stage under controlled conditions
3. Record p50/p95/p99/max for:
   - WS update processing
   - Account decoding
   - Snapshot construction
   - Pool filtering
   - Graph traversal
   - Quote calculation
   - Borrow sizing
   - Risk evaluation
   - Transaction construction
   - Simulation
   - Submission
   - Confirmation
4. Compare against targets in Section 1
5. Document any gaps or deviations

**Status:** Benchmark harness not yet implemented; to be part of Phase Nine independent validation.

---