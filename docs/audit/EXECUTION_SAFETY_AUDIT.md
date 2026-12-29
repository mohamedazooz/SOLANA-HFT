# SOLANA-HFT — Execution Safety Audit

**Baseline Commit:** `6b64322082d26fb63bef8afc7a4b7141a67f1d23`
**Date:** 2026-12-27
**Purpose:** Safety critical analysis of transaction construction, submission, and confirmation pipeline.

---

## 1. Flash Loan Borrow Instruction

### Source File
- `crates/arb-kamino-klend/src/lib.rs::flash_borrow_instruction`

### Safety Controls
| Control | Status | Evidence |
|---|---|---|
| **Borrow amount validation** | ✅ | `calculate_origination_fee(amount, fee_sf)` with `max(Fraction::ONE)` minimum; `>= amount → BorrowTooSmall` |
| **Liquidity check** | ✅ | Reserve `available_liquidity` compared against borrow amount; infeasible → `InsufficientLiquidity` |
| **Price freshness** | ✅ | `price_age` against `MAX_PRICE_AGE_MS` (120000ms); stale reserve → `UnknownFeeInput` |
| **Atomicity** | ✅ | Borrow and repay are separate CPIs; if repay fails, atomic transaction fails entirely | 
| **Index encoding** | ✅ | `borrow_index` computed from final assembled vector; `u8::try_from` with truncation check (V-002) |

### Failure Propagation
- Borrow infeasible → entire route rejected, not partially composed
- `BorrowTooSmall` → candidate size adjusted downward; if below minimum, route rejected
- `InsufficientLiquidity` → route reassessed with smaller loan amount
- `UnknownFeeInput` → route rejected; no fallbacks to assumed prices

### Safety Critical: Never Enable Live Submission
- `Config::default` fails closed: `AppMode::Shadow`, `enable_live_submit=false`, `SignerBackend::Disabled`
- Live submission requires ALL: `APP_MODE=production`/canary, `ENABLE_LIVE_SUBMIT=true`, enabled signer backend, `I_UNDERSTAND_LIVE_TRADING=1`
- No combination of `SOLANA_CLUSTER=mainnet-beta`, `APP_MODE=production`, etc. can enable live submission without all four gates

---

## 2. Swap Instruction Ordering

### Safety Critical: Instruction Sequence Must Match Exact Protocol CPI

#### 2-Leg Route (2-hop: pool A → pool B → repay)
**Instruction Order (verified against composition tests):**
1. Flash loan borrow (KLend)
2. DLMM/CPMM/CLMM swap A→B (leg A)
3. DLMM/CPMM/CLMM swap B→A (leg B)
4. Flash loan repay (KLend)

**Test Evidence:**
- `compose_multi_hop_flash_arb` tests (12 passed) verify tip index and borrow index encoding
- `multi_hop_tip_precedes_borrow_and_repay_encodes_that_index` asserts: `borrow_index == 1`, instruction[0] is tip transfer, flash borrow at index 1, repay data encodes that exact index
- `full_transaction_composes_in_canonical_order` (12 passed) — V1 envelope canonical order

#### N-Hop Route (3..=6 hops)
**Instruction Order:**
1. Flash loan borrow
2..N. DEX swap instructions (one per hop)
N+1. Flash loan repay

**Safety Controls:**
- `compose_multi_hop_flash_arb` (arb-tx/src/compose.rs) validates account metas for each hop
- `plan.route.hops.len()` must be 2..=MAX_ROUTE_HOPS (4 by default, configurable to 6)
- Each hop's pool direction must be consistent (input_mint/output_mint)
- Final instruction is always repay; borrow index = 1 (after tip transfer at index 0)

**V1 Size Cap:** `TX_V1_MAX_ADDRESSES = 64` — total accounts (including system accounts) must not exceed 64.

**V1 Size Cap:** `TX_V1_MAX_SIZE = 4096` — serialized transaction bytes must not exceed 4096.

### Instruction Meta Validation
| Meta Field | Requirement | Validation |
|---|---|---|
| **Signer** | Only system program and flash loan program signers | `solana_program::instruction::check_id` verified |
| **Writable accounts** | Must match program expectations | Each adapter specifies remaining accounts; `validate_fee_snapshot` checks CU and data size |
| **Program ID** | Must match CPI target program | Each adapter provides `DEFAULT_PROGRAM_ID`; verified at composition seal time |
| **Data length** | Must match program discriminator + schema | `solana-program-pack` deserialization; failed → `ArbError::Math` |

---

## 3. Compute Unit Limit

### Two-Pass CU Mode (Measured)

**Default Mode:** `ComputeUnitLimitMode::Measured` (configured in `arb-config`)

**First Pass:**
- Simulate transaction with estimated CU limit
- Measure actual units consumed via `executor.simulator.simulate(&sealed)?`
- If `units_consumed > budget.compute_unit_limit` → `ExecutionOutcome::SimulationFailed`

**Second Pass (if first pass within limit):**
- Re-price priority fee based on measured CU usage
- Re-compute net profit after gated tip repricing
- Re-run risk gate admission
- If pass 2 changes CU → re-compose transaction with new priority fee

**Fallback Mode:** `ComputeUnitLimitMode::Unlimited` — CU limit set to `MAX_COMPUTE_UNIT_LIMIT` (1.4M); no two-pass measurement.

**Hard Cap:** `MAX_COMPUTE_UNIT_LIMIT = 1_400_000` (solana runtime hard limit).

**Safety:** Measured mode may reject feasible routes under tight CU budgets; design intent is fail-closed.

### CU Gating in Execution

```rust
// multihop.rs:781-786
if final_simulation.units_consumed > u64::from(budget.compute_unit_limit) {
    return Err(ArbError::Simulation(SimulationError::ComputeUnits {
        units: final_simulation.units_consumed,
        max: u64::from(budget.compute_unit_limit),
    }));
}
```

**Failure Outcome:** `ExecutionOutcome::Rejected`; no transaction submitted; route marked for re-evaluation.

---

## 4. Account Metas

### V1 Transaction Address Limit
- `TX_V1_MAX_ADDRESSES = 64` — maximum number of account metas in Transaction V1
- `plan.total_required_accounts` must be ≤ 64

**Enforcement:**
```rust
// multihop.rs:683-688
if plan.total_required_accounts > TX_V1_MAX_ADDRESSES {
    return Err(ArbError::Transaction(
        arb_errors::TransactionError::TooManyAccounts { max: TX_V1_MAX_ADDRESSES },
    ));
}
```

**Failure Outcome:** Route rejected; must redesign with fewer hops or consolidated accounts.

### Address Lookup Tables (ALT)
- V1 transactions may use Address Lookup Tables to stay within 4096 byte size limit
- `compose_multi_hop_flash_arb` may return composed transaction with ALT references
- `arb_tx::validate_fee_snapshot` validates fee snapshot against composed transaction (including ALT)
- If ALT needed but not supported → route rejected, redesign required

**Current Status:** Adapter-level account counts typically stay within 64; ALTs used rarely (only in dense multi-hop routes).

---

## 5. Blockhash Expiration

### Blockhash Context
- Current slot + max staleness slots = `effective_max_staleness_slots()`
- Default: `MAX_PRICE_AGE_MS = 120000ms` ≈ 2-3 slots at ~400ms/slot
- Transaction becomes invalid if submitted after blockhash expiry

**Safety Controls:**
1. `blockhash.hash` included in sealed transaction
2. `constraints` include `max_message_size` from `risk.max_message_size`
3. Simulation checks blockhash validity (future-slot rejection)
4. `effective_max_staleness_slots()` gates risk admission

**Expiration Failure:**
- If blockhash expired before submission → transaction fails on-chain with `InvalidBlockhash` error
- Local simulation may pass but on-chain fail → signature tracked in journal as failed
- Recovery: rebuild view with fresh snapshot, re-quote, new blockhash

### Blockhash Freshness in Cycle
```rust
// multihop.rs:697-704
let (mut sealed, mut execution_risk, mut measured_simulation) = self.seal_for_execution(
    &accounts.user,
    &composed,
    &mut budget,
    blockhash.hash,
    &constraints,
    self.effective_max_staleness_slots(),
)?;
```

**seal_for_execution** attaches blockhash to transaction and validates staleness against `effective_max_staleness_slots()`.

---

## 6. Simulation

### Simulation-First Execution Pipeline

**Pipeline Order:**
1. **Build transaction** → `compose_multi_hop_flash_arb` / `compose_flash_arb`
2. **Validate fee snapshot** → `arb_tx::validate_fee_snapshot`
3. **Simulate** → `self.executor.simulator.simulate(&sealed)?`
4. **Check outcomes:**
   - `Ok(())` → proceed to submission gate
   - `Err(SimulationError::ComputeUnits {units, max})` → CU exceeded, abort
   - `Err(SimulationError::PostLegOutputBelowFloor {leg, floor, actual})` → slippage below min-out, abort
   - `Err(ArbError::Risk(...))` → risk gate rejected, abort
   - `Err(ArbError::Transaction(...))` → account meta or size error, abort

**Fail-Closed Guarantee:** 
- A successful quote is **not** proof of a successful transaction
- A successful simulation is **not** proof of landing
- A successful landing is **not** proof of realized profit

**Simulation Outcomes:**
| Outcome | Action |
|---|---|
| `Submitted` | Transaction broadcast to RPC / Jito bundle |
| `BundleSubmitted` | Jito bundle dispatched |
| `Rejected` | Route not submitted; next candidate evaluated |
| `SimulationFailed` | CU exceeded or slippage; route re-evaluated |
| `SimulationOutcome::SimulationBust` | On-chain trade failed; recorded for observability |

### Measured vs Unmeasured CU Mode

| Mode | Behavior |
|---|---|
| `Measured` | Two-pass: simulate → re-price CU → re-simulate if CU changed. May reject under tight budgets. |
| `Unlimited` | Single-pass simulate with `MAX_COMPUTE_UNIT_LIMIT`; no re-pricing. Faster but less accurate CU estimation. |

**Default:** `Measured` (configured in `arb-config::Config::load_or_default`).

---

## 7. Jito / RPC Submission

### Submission Safety (Post-F-001 Fix)

**Pre-F-001 (vulnerable):** `sendTransaction` blind-retried after ambiguous failure → same transaction could be dispatched twice if network timeout occurred after bytes reached wire.

**Post-F-001 (safe):** `sendTransaction` single-attempt only — once a network attempt is made, its outcome is final.

**Failover Behavior:**
- `call_with_failover("sendTransaction", ...)` advances to next endpoint after any network attempt
- Endpoint *selection* failures before any byte is sent (cooldown, quota, unsupported method) still advance to next healthy endpoint
- After bytes are sent, ambiguous failure (timeout/close) → surface to caller, reconcile via pre-dispatch durable journal entry by signature — **no resubmission**

**Jito Bundle Submission:**
- `submit_jito_bundle(bundle)` — sends bundle to Jito relays
- Bundle ID tracked for correlation with local signature
- `ExecutionOutcome::BundleSubmitted { bundle_id }` on success
- No retry after ambiguous bundle failure

**RPC Provider Quota:**
- `QuotaManager` with integer milli-token buckets per provider+method
- Atomic reservation with refund-on-drop unless committed
- 20% safety margin on documented rates
- Conservative assumption policy: effective 1 req/s for unknown hosts
- Bounded jitter exponential backoff

**Never retry indefinitely:** All retry paths have bounded limits and backoff schedules.

---

## 8. Signature Tracking

### Submission Journal v4

**File:** `apps/bot/src/submission_journal.rs`

**Design:**
- WAL (write-ahead log) persisted to disk
- Idempotent by signature: `lookup(signature)` returns `ExistingEntry` if already processed
- Append-only on successful dispatch
- Corruption → fail-closed, reject new submissions for that signature

**Operations:**
```rust
// Insert new signature entry
SubmissionJournal::insert(signature, cycle_data)

// Lookup existing
SubmissionJournal::lookup(signature) → ExistingEntry Option
```

**Failure Modes:**
- Duplicate signature → `JournalError::AlreadyProcessed`; idempotent skip, not resubmitted
- Journal corruption → fail-closed; manual review required to recover
- Missing signature → error; not silently processed

### Reconciliation
- **Pre-dispatch:** Journal entry created before RPC/WS submission attempt
- **Post-dispatch:** Signature tracked; on finalization, reconciliation compares:
  - Pre-submission durable journal state
  - Finalized transaction metadata (fee, tips, balance changes)
  - Actual wallet balance movements (via `transaction_reconciliation.rs`)
- **Mismatch:** Recorded as data integrity issue; does not trigger resubmission

### Kill Switch
- Telegram dashboard or process signal → `kill_switch.engage_manual()`
- All subsequent cycles fail closed at `RiskGate::admit_multi_hop` check (`kill_switch.is_engaged`)
- No new transactions submitted while engaged
- `Telegram dashboard` can `kill:clear` to reset

---

## 9. Failure Classification

### Classification Table

| Failure Stage | Error Type | Recovery | Escalation |
|---|---|---|---|
| **WS/ RPC** | `ProviderError::RateLimited` | Backoff, cooldown gate, switch endpoint | Escalate to next provider in rotation |
| **Quote** | `ArbError::Routing` / `Optimizer` | Skip candidate, evaluate next | None — normal cycle operation |
| **Risk Gate** | `RiskRejection::MaxNotionalExceeded` / `MinNetProfitNotMet` | Route rejected; next candidate | Kill switch → hard stop all execution |
| **Simulation** | `ComputeUnits` exceeded | Re-evaluate with adjusted CU budget | May redesign route with fewer hops |
| **Simulation** | `PostLegOutputBelowFloor` | Reduce slippage tolerance; smaller loan amount | Route re-simulation |
| **Transaction Build** | `TooManyAccounts` / `TransactionTooLarge` | Redesign route (fewer hops, consolidated accounts) | None — structural fix required |
| **RPC Submission** | `RateLimited` (post-failover) | Surface to caller; reconcile journal | Do not resubmit same tx |
| **Confirmation** | `FinalizationTimedOut` | Record PnL as fee-only; no token deltas | Rebuild view, quote from fresh snapshot |
| **Reconciliation** | Zero-sum identity mismatch | Log data integrity issue; no operational impact | Investigative; not execution-affecting |

### Classification Rules
1. **Every failure path must have a provable progress condition or bounded iteration count** (optimizer.rs:978+)
2. **No silent error swallowing** — all errors propagate as `ArbResult` with explicit error type
3. **Fail-closed by default** — if uncertain, reject; never assume or guess
4. **Duplicate submission protection** — Journal v4 idempotent by signature
5. **Risk gate is independent and authoritative** — route selection score should never override RiskGate admission

---

## 10. Reconciliation of Actual Balance Changes

### Finalized Transaction Accounting

**Reconciliation Pipeline:**
1. `getSignatureStatuses(signatures)` — fetch finalized status from RPC
2. `getTransaction(V1, finalized)` — fetch transaction with V1 support, including metadata
3. `reconcile_wsol_flash_loan_profit` — compute zero-sum identity

**Lamport Delta Zero-Sum Identity (from `transaction_reconciliation.rs`):**
```
 pre-trade wallet lamports  +  post-trade wallet lamports change  =  fee + tip + rent
```
- WSOL ATA lamport deltas back token deltas 1:1
- Excluding token delta from rent/lamport attribution when `loan_mint == WSOL`
- Zero-sum identity test: `reconciles_wsol_flash_loan_profit_without_lamport_double_count` pins realized PnL at +2,958,935 lamports for devnet-style fixture

**Token Delta Reconciliation:**
```
 pre-trade token balances  +  post-trade token deltas  =  gross output - borrow - fees - tips
```
- Per-ATA delta: `(mint, delta_lamports_or_token_units)`
- Rent deduction: when `loan_mint == WSOL`, rent excluded from lamport→token conversion

**Realized PnL Ledger v2:**
- `realized_pnl_ledger::record_trade(timestamp)` — records per-trade PnL
- `realized_pnl_ledger::raw_replay_uses_conservative_signed_rounding_for_fractional_values` — audit trail for fractional rounding
- Idempotent across restarts (WAL-anchored)

**Reconciliation Failure Modes:**
- Double-counting of lamport/token deltas → detected by zero-sum test; logged as data integrity issue
- Missing token account → `UnknownAccount`; opportunity rejected in post-mortem
- Rent double-counted → excluded when `loan_mint == WSOL` (1:1 SOL attribution)
- Slot divergence between local view and finalized RPC → view rebuild required before next quote

---

## 11. Submission Safety Summary

### Gates Enabled (Default Shadow Mode)

| Gate | Default State | Required for Live Opt-In |
|---|---|---|
| `APP_MODE` | `shadow` | `production` or `canary` |
| `enable_live_submit` | `false` | `true` (explicit set) |
| `SignerBackend` | `disabled` | enabled (keypair configured) |
| `I_UNDERSTAND_LIVE_TRADING` | not set | `1` (explicit acknowledgment) |
| `CONFIG_PROFILE` | `shadow` | `production` or custom |

**No combination** of `SOLANA_CLUSTER=mainnet-beta`, `APP_MODE=production`, `ENABLE_LIVE_SUBMIT=true`, signer, or `I_UNDERSTAND_LIVE_TRADING=1` can enable live submission **without all four gates being explicitly satisfied**.

### Shadow Mode Guarantees
- No transaction submission ever occurs
- All quotes are simulated; simulation results recorded for observability only
- Risk gate admitted routes only; all costs and profits computed exactly
- Signature tracking inactive (no journal entries written)
- Confirmation/reconciliation disabled (no finalization wait)

### Production Opt-In Checklist (Must All Pass)
- [ ] `APP_MODE=production` (or `canary`)
- [ ] `enable_live_submit=true` in config/env
- [ ] `SignerBackend=enabled` with valid keypair
- [ ] `I_UNDERSTAND_LIVE_TRADING=1` in environment
- [ ] All P0/P1 defects resolved (critical and core functionality)
- [ ] Independent review completed
- [ ] Regression tests cover identified defects
- [ ] CI green (all tests pass)
- [ ] Protocol adapters validated with differential evidence

**If any gate fails → remain in Shadow mode.** Do not enable live execution without explicit human approval.

---