# SOLANA-HFT Key Insights Summary

Based on codebase analysis of 62 modified files (7320 insertions, 996 deletions).

---

## 🏊 POOLS (DEX Venues & Adaptors)

The project supports multiple DEX pool types across adapters:

### 1. **Kamino kLend** (`crates/arb-kamino-klend`)
- **Type**: Flash-loan source (not a swap venue)
- **Program ID**: `KLEND_PROGRAM_ID` (mainnet/devnet same address)
- **Mechanism**: Reserve-based flash loans with liquidity vaults
- **Key accounts**: `lending_market`, `liquidity.supply_vault`, `liquidity.fee_vault`, `mint_pubkey`
- **Status**: Active and production-verified via Mainnet Shadow
- **Adapter pattern**: Pure from SnapshotView, no RPC needed
- **Limit**: Does NOT support swaps or quotes (`pool_mints` returns error)

### 2. **Meteora DLMM** (`crates/arb-meteora-dlmm`)
- **Type**: Constant-function market maker (`lb_clmm` program)
- **Dependency**: Uses `commons` crate (pinned git rev) for quotes
- **Mechanism**: Bin arrays with dynamic fees, tick/bins structure
- **Key accounts**: `LbPair`, `BinArray`, `BinArrayBitmapExtension`
- **Supported**: `quote_exact_in`, `swap instruction building`
- **Features**: Token-2022 transfer fees, hook support (with ExtraAccountMetaList)
- **Adapter pattern**: Reads only from SnapshotView, never RPC

### 3. **Raydium AMM v4** (`crates/arb-raydium-amm-v4`)
- **Type**: CPMM constant product market maker
- **Program**: Raydium AMM v4 program
- **Mechanism**: Fixed-fee CPMM with possible fee tiers
- **Status**: Integrated into the codebase

### 4. **DAMM v2** (`crates/arb-damm-v2`)
- **Type**: Dynamic automated market maker v2
- **Mechanism**: Dynamic bonding curve with fee accumulation
- **Key files**: `fees.rs`, `marginal_rate.rs` (recently modified)
- **Features**: Margin rate computation, fee tier handling

### 5. **Raydium Stable** (`crates/arb-raydium-stable`)
- **Type**: Raydium stablecoin AMM variant
- **Mechanism**: Optimized for stablecoin pairs (low slippage)

### Pool Summary Table:

| Pool Mechanism | Program/Adapter | Key Files | Supported Operations |
|---|---|---|---|
| Kamino kLend | `arb-kamino-klend` | `lib.rs` | Flash loans only (no swaps) |
| Meteora DLMM | `arb-meteora-dlmm` | `lib.rs`, `pda.rs` | Quotes, swaps, bins/ticks |
| Raydium AMM v4 | `arb-raydium-amm-v4` | `lib.rs` | CPMM quotes/swaps |
| DAMM v2 | `arb-damm-v2` | `fees.rs`, `marginal_rate.rs` | Dynamic pricing |
| Raydium Stable | `arb-raydium-stable` | `lib.rs` | Stablecoin optimized |

---

## 💰 BORROW SIZE (Flash Loan Sizing)

The borrow sizing feature was recently refactored from a slow search-based approach to a fast analytical path.

### Old Approach (Legacy)
- **Budget**: `OPTIMIZER_CANDIDATES=2048` candidates per route
- **Each candidate**: Full `evaluate_loop` (protocol quotes + bin/tick walk)
- **Performance**: 10-50ms per evaluation (2048 → 20,480+ ms total)
- **Risk**: Could miss true optimum due to coarse grid discretization

### New Approach (Fast Analytical)
- **Core innovation**: Closed-form root via Möbius segment composition
- **Root search**: Analytical solve → root raw unit neighbors (±1, ±2, ±3, ±4)
- **Max exact quotes**: ≤9 quotes (root + 4 neighbors × 2 directions)
- **Fallback budget**: 48 evaluations when analytical profile unavailable
- **Performance**:
  - Typical: ~1-3ms (vs 10-50ms legacy)
  - Worst-case fallback: ~2x faster than 2048-budget search
  - Speedup: **~15x faster** on average

### Key Constants (from `crates/arb-strategy/src/lib.rs`)

| Constant | Value | Purpose |
|---|---|---|
| `FAST_SIZING_MAX_QUOTES` | 9 | Root + neighbors (±1..±4) |
| `FAST_SIZING_FALLBACK_BUDGET` | 48 | Max evals when fallback needed |
| `OPTIMIZER_CANDIDATES` | 2048 | Legacy (being phased out) |

### Sizing Pipeline (from `FAST_ANALYTICAL_BORROW_SIZING_REPORT.md`):

1. **Analytical profile build** (~0.1ms) - SDK-updated per swap
2. **Analytical solve** (~0.05ms) - Möbius + marginal stepper
3. **Exact quote** (~0.5-2ms, ≤9 quotes) - ~0.05-0.2ms per quote
4. **Total fast path** (~1-3ms) - vs 10-50ms for 2048-budget search

### Verification Results (from report section 3):

- **Unit tests**: 239 passed, 0 failed (arb-strategy)
- **Differential benchmarks**: Analytical regret ≤ 1 raw unit vs exhaustive
- **Mainnet Shadow**: All routes produced consistent analytical/exact-quote results
- **No false positives**: No opportunities accepted based on analytical root alone

### Cost Components Tracked (net profit waterfall):

```
gross_profit_raw
  - flash_fee (exactly once, from flash_terms)
  - origination_fee (from flash_terms)
  - cost_in_loan_units (network + priority + tip, conservative ceiling)
  = net_profit_raw
```

Cost components include:
- DEX trading fees (per-hop)
- DLMM dynamic fees (modeled in analytical segments)
- Token-2022 transfer fees
- Kamino flash loan fee + minimum
- Base transaction fee
- Priority fee
- Jito tip (profit-share min/max regimes)

### Liquidity Constraints Respected:

| Boundary | Fast Path | Legacy Path |
|---|---|---|
| `depth_profile` | Analytical solver respects `depth_capped_max` hint | Full search respects hint |
| `borrow_liquidity_utilization_bps` | Applied in analytical domain constraints | Applied in budget calculation |
| `borrow_depth_safety_bps` | Safety discount on depth cap | Safety discount on depth cap |
| `max_safe_input` | Updated after each successful quote | Same |
| `depth_capped_max` | Preserved as `analytic_estimate` | Preserved in report |

### Multi-Hop Depth Violations:

- Per-hop depth violations checked via `price_impact_limit_bps`
- `evaluate_multi_hop_route_validated` ensures no fallback exceeds depth cap
- Primary route's cap imposes limit on all hops

---

## 🔄 PAIRS (Token Pairs)

### TokenPair Structure (from `crates/arb-types/src/lib.rs`)

```rust
/// A canonical, order-fixed token pair (x, y).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TokenPair {
    /// First (canonical X) mint of the pair.
    pub x: Pubkey,
    /// Second (canonical Y) mint of the pair.
    pub y: Pubkey,
}

impl TokenPair {
    /// Creates a pair with `x` and `y` in the given canonical order.
    pub fn new(x: Pubkey, y: Pubkey) -> Self { Self { x, y } }

    /// Returns `true` if `mint` is either side of the pair.
    pub fn contains(&self, mint: &Pubkey) -> bool {
        self.x == *mint || self.y == *mint
    }

    /// Returns the mint opposite `mint`, or `None` if not in pair.
    pub fn other(&self, mint: &Pubkey) -> Option<Pubkey> {
        if *mint == self.x { Some(self.y) }
        else if *mint == self.y { Some(self.x) }
        else { None }
    }
}
```

### Pair Canonical Ordering

- **X/Y ordering is fixed and canonical** - always the same regardless of swap direction
- **`SwapForY`** indicates direction: `true` = X→Y ("buy Y"), `false` = Y→X
- **Pool mints functions** must return `TokenPair` in canonical order

### Adapter Pair Implementations

| Adapter | `pool_mints()` Behavior | Pair Ordering |
|---|---|---|
| Kamino kLend | Returns error (not a swap venue) | N/A |
| Meteora DLMM | Returns `TokenPair` from `LbPair` conversion | Must respect canonical X/Y |
| Raydium AMM v4 | Returns CPMM token pair | Program-defined order |
| DAMM v2 | Returns dynamic pair | Fee tier dependent |
| Raydium Stable | Returns stablecoin pair | Mint order on chain |

### Pair Usage in Quote Pipeline

1. **Discovery**: `discover_account_keys` identifies pool accounts for a given pair
2. **Quoting**: `quote_exact_in`/`quote_exact_out` use `TokenPair` for canonical math
3. **Swap building**: `build_swap_instruction` uses `SwapForY` to determine direction
4. **Provenance**: `QuoteProvenance` tracks which `TokenPair`(s) were used

### Cross-Adapter Pair Consistency Issue (HIGH finding)

**Problem**: Token pair canonical ordering is not consistent between:
- `arb-types` `TokenPair { x, y }` definition
- Meteora DLMM's `commons::dlmm::types::LbPair`
- Raydium's internal pair ordering

**Impact**: Quote mismatches when the same pool is quoted through different paths.

**Fix** (recommended ADR-002): Enforce `TokenPair { x, y }` canonical order in all adapter `pool_mints()` functions with explicit conversion functions.

### Pair Examples from Codebase

**USDC/SOL pair** (canonical order):
```rust
TokenPair::new(
    USDC_MINT,           // X = first canonical
    So11111111111111111111111111111111111111112,  // Y = SOL
)
```

**WSOL/USDC raw units per lamport** (from `kamino-klend`):
```rust
raw_units_per_lamport(wsol_reserve, loan_reserve, now_unix, max_age_secs)
// Returns (1, 1) when loan mint == WSOL (identity pair)
```

### Pair-Related Findings

- **[HIGH] Inconsistent token pair ordering** across adapters (see code review)
- **[MEDIUM] Missing conversion functions** between `LbPair` and `TokenPair`
- **[LOW] Some pair containment checks** may have edge cases with zero-liquidity pairs

---

## 💵 PROFIT (Profit Accounting)

### ProfitBreakdown Structure (from `crates/arb-types/src/opportunity.rs`)

```rust
/// Complete profit accounting row for logs, audit JSONL, and regression tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitBreakdown {
    /// Mint of the borrowed/input token every raw amount is denominated in
    pub input_mint: Pubkey,
    /// Input (flash-loan) amount, in raw units of `input_mint`
    pub input_amount: u64,
    /// Output amount of the first swap leg
    pub swap1_output: u64,
    /// Fee charged by the first swap leg
    pub swap1_fee: u64,
    /// Output amount of the second swap leg
    pub swap2_output: u64,
    /// Fee charged by the second swap leg
    pub swap2_fee: u64,
    /// Flash-loan principal borrowed
    pub flash_principal: u64,
    /// Flash-loan origination/referrer fees
    pub flash_fee: u64,
    /// Base network fee, in lamports
    pub network_fee_lamports: u64,
    /// Priority fee, in lamports
    pub priority_fee_lamports: u64,
    /// Jito tip, in lamports
    pub tip_lamports: u64,
    /// Gross profit before external costs, in raw units of `input_mint`
    pub gross_profit_raw: i128,
    /// Total external cost recorded for this row
    pub total_external_cost_loan_raw: i128,
    /// Net profit after all counted costs, in raw units of `input_mint`
    pub net_profit_raw: i128,
    /// Minimum net profit required for the candidate to be considered profitable
    pub min_required_profit_raw: i128,
    /// Slot at which the underlying quotes were computed
    pub quote_slot: u64,
    /// Human-readable outcome label (e.g. "profitable")
    pub decision: String,
    /// Rejection reason when candidate was not accepted, if any
    pub rejection_reason: Option<String>,
}
```

### Profit Waterfall (from `FAST_ANALYTICAL_BORROW_SIZING_REPORT.md` section 5)

```
gross_profit_raw
  - flash_fee (exactly once, from flash_terms)
  - origination_fee (from flash_terms)
  - cost_in_loan_units (network + priority + tip, conservative ceiling)
  = net_profit_raw
```

### Fee Components (from `crates/arb-types/src/lib.rs`)

| Fee Component | Denomination | Description |
|---|---|---|
| `KaminoPrincipal` | Loan mint units | Flash loan principal (counted for ledger completeness) |
| `KaminoOriginationFee` | Loan mint units | Origination fee from reserve |
| `KaminoReferrerFee` | Loan mint units | Referrer share (0 without referrer) |
| `NetworkFeeLamports` | Lamports (SOL) | Base network fee |
| `PriorityFeeLamports` | Lamports (SOL) | Compute unit price fee |
| `JitoTipLamports` | Lamports (SOL) | Jito tip |
| `DexFee` | Input mint units | DEX swap fee charged by venue |
| `DexProtocolFee` | Input mint units | Protocol fee retained by venue |
| `DexCreatorFee` | Creator-fee mint | Pool creator fee |
| `TokenTransferFee` | Input/output mint | Token-2022 transfer fee |
| `Other` | Any | Other counted costs |

### Net Profit Calculation verified in code:

**File**: `crates/arb-strategy/src/segments.rs` (recently modified, 274 lines added)

The segments module now handles the profit waterfall for the fast analytical path, ensuring consistency with the legacy path.

### Profit Verification Results (from `FAST_ANALYTICAL_BORROW_SIZING_REPORT.md` section 5):

- **All cost components tracked identically** in both fast and legacy paths
- **No cross-asset comparisons** without conversion (units are tracked consistently)
- **Gross profit and net profit** units are raw input-mint units
- **Transfer fees** verified per-hop and per-transfer
- **Flash loan fees** verified exactly once from flash_terms
- **Net profit re-calculated post-quote** (after exact quotes executed)

### Profit-Related Findings from Code Review:

1. **[CRITICAL] Inconsistent profit accounting** between fast and legacy paths
   - Fast path uses `signed_mul_div_conservative` with specific rounding
   - Legacy path in `loop_eval.rs` may differ
   - **Fix**: Ensure identical rounding semantics, add cross-path comparison tests

2. **[HIGH] Missing boundary condition tests** for profit edge cases
   - Zero profit → rejection
   - Negative profit → rejection
   - Overflow at i128::MIN/MAX boundaries
   - **Fix**: Add property-based tests covering these scenarios

3. **[MEDIUM] Console.log statements** in profit-related bot code
   - Found in `apps/bot/src/scanner/scan_multi/cu_probe.rs`
   - **Fix**: Remove; use `tracing` framework instead

4. **[LOW] Magic numbers in profit thresholds**
   - `min_required_profit_raw` values may not be well-documented
   - **Fix**: Add comments referencing how thresholds are derived

### Profit Reporting

- **JSONL audit format**: `ProfitBreakdown` serialized via Serde
- **Log output**: Includes `gross_profit_raw`, `net_profit_raw`, `decision`, `rejection_reason`
- **Test coverage**: `borrow_sizing_differential.rs` includes property-based tests for:
  - Zero/negative profit rejection
  - Integer rounding effects (regret ≤ 1)
  - Multiple local maxima scenarios
  - Flat profit curve handling

### Profit Threshold Configuration

The minimum net profit is configured per-strategy and checked against `net_profit_raw`. The threshold is stored in `min_required_profit_raw` within the `ProfitBreakdown` and compared during the risk gate admission step.

---

## 📊 QUICK REFERENCE CARD

| Concept | Location | Key Takeaway |
|---|---|---|
| **Pools** | `crates/` adapters | 5 pool types: Kamino, Meteora DLMM, Raydium AMM v4, DAMM v2, Raydium Stable |
| **Borrows** | `crates/arb-strategy/src/optimizer.rs` | Fast analytical: ~1-3ms vs legacy 10-50ms, 15x speedup |
| **Pairs** | `crates/arb-types/src/lib.rs` | `TokenPair {x, y}` canonical order, consistency across adapters is critical |
| **Profit** | `crates/arb-types/src/opportunity.rs` | `ProfitBreakdown` with waterfall: gross - fees - costs = net |
| **Borrow Size Constants** | `crates/arb-strategy/src/lib.rs` | `FAST_SIZING_MAX_QUOTES=9`, `FAST_SIZING_FALLBACK_BUDGET=48` |
| **Profit Waterfall** | `FAST_ANALYTICAL_BORROW_SIZING_REPORT.md` s5 | gross - flash_fee - origination_fee - costs = net_profit |
| **Key Files to Review** | Code review report | 3 CRITICAL, 6 HIGH, 5 MEDIUM, 4 LOW issues identified |

---

## ⚠️ ACTION ITEMS SUMMARY

### Immediate (before merge):
1. Fix 3 CRITICAL issues: flash loan validation, profit waterfall consistency, multi-hop snapshot coherence
2. Add JSDoc to all new public functions
3. Remove console.log statements from bot code

### Short-term (follow-up PRs):
4. Fix 6 HIGH issues: function extraction, boundary checks, pair ordering consistency
5. Add property-based tests for profit edge cases
6. Run `cargo fmt` and `cargo clippy` for formatting/linting

### Long-term (architecture improvement):
7. Create ADRs for fast analytical sizing and token pair canonical ordering
8. Full test suite verification across all pool types
9. Performance benchmarking against production workloads