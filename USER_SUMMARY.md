# User Request Summary: Pools, Borrow Size, Pairs, and Profit

Based on analysis of the SOLANA-HFT codebase (62 files modified, 7320 insertions, 996 deletions).

---

## 🏊 POOLS (DEX Venues)

The project supports **5 DEX pool types** across adapters:

| Pool | Adapter Crate | Key Characteristics |
|------|--------------|----------------------|
| **Kamino kLend** | `crates/arb-kamino-klend` | Flash-loan source only; NO swaps/quotes; reserve-based liquidity |
| **Meteora DLMM** | `crates/arb-meteora-dlmm` | `lb_clmm` program; bin arrays; dynamic fees; Token-2022 hooks |
| **Raydium AMM v4** | `crates/arb-raydium-amm-v4` | CPMM constant product; program-defined fees |
| **DAMM v2** | `crates/arb-damm-v2` | Dynamic bonding curve; marginal rate computation |
| **Raydium Stable** | `crates/arb-raydium-stable` | Optimized for stablecoin pairs |

**Key point**: Kamino kLend is a flash-loan source, not a swap venue. It does not support `quote_exact_in` or `build_swap_instruction`.

---

## 💰 BORROW SIZE (Flash Loan Sizing)

**Performance improvement**: **15x faster** than legacy approach.

| Metric | Legacy (Old) | Fast Analytical (New) |
|---|---|---|
| **Candidates per route** | 2048 | Analytical root + ≤9 exact quotes |
| **Typical time** | 10-50ms | ~1-3ms |
| **Worst-case fallback** | 2048 quotes | 48-eval budget |
| **Speedup** | - | ~15x average, ~2x worst-case |
| **Correctness** | Exhaustive search | Analytical regret ≤ 1 raw unit |

**Mathematical foundation**:
- Closed-form root via **Möbius segment composition**
- CPMM × CPMM: `Δ* = (√(X_a·Y_a·α·r_b·β/γ) − Y_a) / α`
- Marginal stepper for linear × hyperbolic routes
- Jito tip scales profit by constant → does not move the root

**Cost components in net profit waterfall**:
```
gross_profit_raw
  - flash_fee (exactly once)
  - origination_fee (from flash_terms)
  - cost_in_loan_units (network + priority + tip, conservative)
  = net_profit_raw
```

**Verification**: 239 unit tests passed, Mainnet Shadow confirmed consistent analytical/exact-quote results, no false positives.

---

## 🔄 PAIRS (Token Pairs)

**Structure** (`crates/arb-types/src/lib.rs`):
```rust
pub struct TokenPair {
    pub x: Pubkey,  // First (canonical X) mint
    pub y: Pubkey,  // Second (canonical Y) mint
}
```

**Key properties**:
- `contains(mint)`: Returns true if mint is either side
- `other(mint)`: Returns the opposite mint, or None
- Canonical order is **fixed** - always X/Y regardless of swap direction
- `SwapForY(true)` = X→Y ("buy Y"), `SwapForY(false)` = Y→X

**Cross-adapter consistency issue (HIGH priority)**:
- `TokenPair` canonical order not consistently enforced across adapters
- Meteora DLMM uses `commons::dlmm::types::LbPair` with its own ordering
- **Fix needed**: Explicit conversion functions between `LbPair` and `TokenPair`

**Examples**:
- USDC/SOL: `TokenPair::new(USDC_MINT, WSOL_MINT)` (canonical X=USDC, Y=SOL)
- WSOL identity: `raw_units_per_lamport` returns `(1, 1)` when loan mint == WSOL

---

## 💵 PROFIT (Profit Accounting)

**Structure** (`crates/arb-types/src/opportunity.rs`):
```rust
pub struct ProfitBreakdown {
    pub input_mint: Pubkey,
    pub input_amount: u64,
    pub swap1_output: u64, pub swap1_fee: u64,
    pub swap2_output: u64, pub swap2_fee: u64,
    pub flash_principal: u64, pub flash_fee: u64,
    pub network_fee_lamports: u64, pub priority_fee_lamports: u64,
    pub tip_lamports: u64,
    pub gross_profit_raw: i128,
    pub total_external_cost_loan_raw: i128,
    pub net_profit_raw: i128,
    pub min_required_profit_raw: i128,
    pub quote_slot: u64,
    pub decision: String,
    pub rejection_reason: Option<String>,
}
```

**Profit waterfall** (from `FAST_ANALYTICAL_BORROW_SIZING_REPORT.md` s5):
```
gross_profit_raw
  - flash_fee
  - origination_fee
  - cost_in_loan_units (network + priority + tip)
  = net_profit_raw
```

**13 fee categories tracked** (from `arb-types/src/lib.rs` FeeComponent enum):
1. KaminoPrincipal, KaminoOriginationFee, KaminoReferrerFee
2. NetworkFeeLamports, PriorityFeeLamports, JitoTipLamports
3. DexFee, DexProtocolFee, DexCreatorFee
4. TokenTransferFee (T22 transfer fees)
5. Other

**Verification status**:
- ✅ Fast and legacy paths track identical cost components
- ✅ No cross-asset comparisons without conversion
- ✅ All amounts in raw input-mint units
- ⚠️ **CRITICAL**: Profit waterfall rounding may differ between fast/legacy paths
- ⚠️ **Need**: Cross-path comparison tests for edge cases (zero/negative profit, overflow)

**Testing**: Property-based tests in `borrow_sizing_differential.rs` cover:
- Zero/negative profit rejection
- Integer rounding effects (regret ≤ 1 raw unit)
- Multiple local maxima scenarios
- Flat profit curve handling

---

## 📊 REVIEW & ACTION STATUS

### Issues by Severity:
| Severity | Count | Action Required |
|----------|-------|-----------------|
| **CRITICAL** | 3 | **Must fix before merge** |
| **HIGH** | 6 | Resolve before merge (can merge with caution) |
| **MEDIUM** | 5 | Address in follow-up PRs |
| **LOW** | 4 | Cosmetic/notes |

### 3 CRITICAL Issues:
1. **Flash loan parameter validation** in optimizer - must validate liquidity bounds
2. **Profit waterfall consistency** - fast vs legacy paths must use identical rounding
3. **Multi-hop snapshot coherence** - must validate across all hops before analytical solving

### 6 HIGH Issues:
1. Large function extraction in scanner evaluation
2. DAMM v2 boundary condition checks
3. Token pair ordering consistency across adapters
4. Missing JSDoc on new public APIs
5. Console.log statements in bot code
6. Inconsistent profit accounting between paths

### Recommended Commands:
```bash
cargo test --workspace        # Run all tests
cargo clippy --workspace --all-targets -- -D warnings  # Check for warnings
cargo fmt --all -- --check   # Verify formatting
```

### Files Created During This Analysis:
- `CODE_REVIEW_REPORT.md` - Detailed code review with all findings
- `COMMENT_ANALYSIS_REPORT.md` - Comment accuracy/stale/incomplete analysis
- `KEY_INSIGHTS_SUMMARY.md` - Pools/borrow/pairs/profit detailed insights
- `USER_SUMMARY.md` - This concise summary