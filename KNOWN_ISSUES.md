# Known Issues — Fresh Audit (this session)

Each finding: ID, severity, file/line, evidence, status. Baseline `9dc6ceb`.

## Fixed in this session

### F-001 · S3 · garbled multi-line error string in Jito policy rejection
- **Where:** `apps/bot/src/scanner/scan_multi/pricing.rs` (`resolve_jito_tip_policy`)
- **Evidence:** The rejection message for
  `SCAN_JITO_TIP_LAMPORTS` set while `JITO_BUNDLE_ENABLED=false` contained a
  run of ~17 interior spaces (`"...ENABLED=false;                  enable..."`)
  from an earlier manual line-wrap, so operator logs and reports showed a
  corrupted reason string.
- **Impact:** Cosmetic/observability only; rejection logic itself was correct.
- **Fix:** Rewrapped as a proper Rust continued string literal.
- **Test:** Existing `jito_tip_policy_matches_bundle_execution_configuration`
  covers the rejection path; `cargo fmt`/`clippy -D warnings` clean.

## Reviewed and verified clean (no action)

### V-001 · Bellman outer sizing loop (`crates/arb-strategy/src/graph.rs`)
- Budget handling (`max_candidates == 0` → adaptive 128; clamp 2..=512),
  depth-boundary reservation (`budget/4`), `skipped_by_budget` accounting, and
  `candidate_set_fully_evaluated()` (requires zero budget skips, zero
  truncated searches, zero depth truncation) are mutually consistent. The
  scanner refuses to call a loan amount "optimal" unless that flag holds —
  verified in `apps/bot/src/scanner/scan_multi/evaluation.rs`.

### V-002 · Dynamic Jito-tip fixed-point iteration (`evaluation.rs`)
- The `tip = bps × gross_profit` ↔ Bellman re-sizing loop is bounded
  (≤ 2 iterations + final convergence check) and marks
  `dynamic_tip_converged=false` on non-convergence, which downgrades the
  candidate to non-executable. No unbounded loop, no silent tip drift.

### V-003 · Incremental cycle evaluation (`apps/bot/src/cycle.rs`, commit `9dc6ceb`)
- Dirty-loop gating skips loops whose tracked accounts did not change; Clock
  sysvar is correctly excluded from dirty-key attribution; full sweep every
  16 cycles (plus when `loops ≤ 8` or `all_loops_dirty`) bounds staleness.
  Deferred loops re-enter via batch HTTP hydration with write-version bumps;
  on hydration failure the cycle reports an error rather than quoting with
  stale state. Optional-key tracking (`optional_keys`) prevents false
  `missing` diagnostics for optional bitmap/tick-array accounts.

### V-004 · WSOL reconciliation rule (`apps/bot/src/transaction_reconciliation.rs`)
- WSOL ATA lamport deltas back token deltas 1:1; excluding the token delta
  from the rent/lamport attribution when `loan_mint == WSOL` is correct, and
  the zero-sum identity test
  (`reconciles_wsol_flash_loan_profit_without_lamport_double_count`) pins
  realized PnL at +2,958,935 lamports for the recorded devnet-style fixture.

### V-005 · Devnet endpoint isolation (`crates/arb-config/src/env.rs`)
- Devnet cluster now prefers `DEVNET_*`/`SOLANA_DEVNET_RPC_URL`/`SHYFT_DEVNET_RPC_URL`
  over mainnet `RPC_HTTP_URL`, and only falls back to mainnet fallback lists when
  no devnet-specific fallback exists. Regression test
  `devnet_cluster_prefers_devnet_urls_even_when_mainnet_rpc_and_ws_are_set`
  pins the behavior.

### V-006 · Slot-lag divergence suppression (`crates/arb-state/src/reconcile.rs`)
- An account whose owner+data digest are identical at a newer finalized slot is
  no longer reported as slot lag (it is byte-identical; the lag is inert).
  Divergent data at any slot delta is still reported. Regression test added
  upstream in `9dc6ceb`.

## Resolved in this session (implementation)

### R-001 · Multi-hop (>2) scanner simulation gap — **RESOLVED**
- **Was:** The V1 composer (`compose_multi_hop_flash_arb`) and the live engine
  multi-hop stage (`arb-executor::engine::run_once_multi_hop`, wired in
  `cycle.rs::run_multi_hop_stage` for 3..=6 hops) both supported N-hop
  execution, but the scanner's simulator only composed the 2-hop
  `compose_flash_arb`; candidates with >2 hops were never simulated and were
  reported `positive_quote_multi_hop_executor_not_ready`.
- **Implemented:** `apps/bot/src/scanner/scan_multi/simulation.rs` now provides
  `multi_hop_token_accounts` (loan ATA + one intermediate ATA per non-closing
  hop, same canonical ATA PDA as the engine's `transports::derive_ada` — pinned
  by test), `ensure_multi_hop_simulation_prerequisites` (payer + loan ATA +
  all intermediate ATAs must exist, fail-closed), and `simulate_multi_hop_plan`
  (engine-identical constraints: `TxExecutionLimits::multi_hop_min_outputs`
  per-hop slippage floors + closing repayment floor, V1 seal, same transport).
  `evaluation.rs` routes >2-hop plans into this path and drops the stale
  not-ready status; `route_executable_by_current_composer` now reflects the
  real 2..=6-hop support.
- **Tests:** 2 new regression tests (engine/scanner ATA derivation parity +
  hop order; fail-closed missing-mint rejection). Full suite: 624 passed, 0 failed.

## Open limitations (carried, verified still accurate)

- **L-001 · Multi-hop execution surface (superseded by R-001):** the original
  limitation — 2-hop-only composition — is resolved (see R-001 above).
  Remaining nuance: a 3..=6-hop live submission requires all intermediate
  ATAs to exist for the paying wallet; missing accounts fail closed at
  admission (engine) and at simulation prerequisites (scanner) with an
  explicit reason.
- **L-002 · Non-WSOL loan valuation:** requires a Kamino reserve price within
  `MAX_PRICE_AGE_MS`, an explicit `LOAN_MINT_RAW_PER_LAMPORT[_MINT]` env
  ratio, or a WSOL-bridge route fallback (conservative side). Otherwise the
  candidate is rejected with `UnknownFeeInput` — fail-closed, not a correctness bug.
- **L-003 · Measured hot-path p99 under production WS load** remains
  unmeasured in CI; unit tests verify histogram wiring only
  (`docs/audit/KNOWN_LIMITATIONS.md`).
- **L-004 · Windows OpenSSL:** `windows-openssl-vendored` is `cfg(windows)`-only;
  Linux CI (system OpenSSL) is authoritative. This sandbox required a local
  `OPENSSL_DIR` (see ENGINEERING_BASELINE.md) — environment-specific, no repo change.

## Deletion registry

No code was deleted in this session; nothing to register. The freshest
candidate for future dead-code review remains `docs/` archive material
(`docs/archive/`), which is documentation, not compiled code.
