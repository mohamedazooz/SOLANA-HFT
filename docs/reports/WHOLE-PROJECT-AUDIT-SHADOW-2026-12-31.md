# Whole-Project Audit + Fix (Shadow) — 2026-12-31

Locked scope (user-confirmed): full audit + fix, Shadow/read-only only (zero live
submission), including all modified + untracked files (Phase 6–20), priority =
safety/profit. Executed directly. Split: **Part 1 (this report) = Phase 20 P0
safety/profit fixes RC-04 / RC-02 / RC-07(partial)**. Remaining Part 2 listed in §7.

## 1. Baseline (runtime evidence, before any edit)

- Branch `feat/phase4-phase5-20261230`, HEAD `a23ecd7`; 17 modified files + untracked
  Phase 6–20 code/reports/artifacts at start.
- `cargo fmt --all -- --check` → exit 0.
- `cargo test --workspace` → **1575 passed, 0 failed, 2 ignored**.
- `cargo clippy --workspace --all-targets -- -D warnings` → exit 0.

## 2. Hypotheses (debug session 66798e) and verdicts

Instrumentation: NDJSON appends to `.cursor/debug-66798e.log`, each wrapped in
`// #region agent log`, hypotheses A–D. Log cleared via Delete tool before the
post-fix run. Instrumentation was removed after user confirmation (see §8).

| ID | Hypothesis | Verdict | Evidence |
|----|-----------|---------|----------|
| A | RC-04: certified snapshot accepted regardless of quote slot vs latest update | **CONFIRMED** | Pre-fix log: `certified=true, quote_slot=Some(100), latest=Some(100), result_revision=3` accepted (test asserted `CertifiedImmutableSnapshot`); code had no slot comparison at all. Post-fix log adds `quote_slot=Some(99)` and `quote_slot=None` with `certified=true`, both now rejected (test passes). |
| B | RC-03: 25k priority-fee floor masks live samples while tagged complete | **INCONCLUSIVE from runtime log** | Pre-fix logs: `rate=100000, unbounded=40000, flat=25000 → sample_converted`; `rate=1, flat=0 → 1`; overflow case capped. No sampled case hit the floor. Code does floor (`unbounded <= flat → flat_fallback`), which is conservative (overstates fee). **No behavior change made** — floor policy is a human decision (Phase 20 P0-3). |
| C | RC-02: sizing budget silently clamped 2048→48; unproven analytical edge accepted | **CONFIRMED** | Logs: caller 16 → fallback 16 (clamp bound 48 in code); Phase 19 artifacts show `configured_candidate_budget=2048` with `optimizer_evaluation_budget=48` in every report. Code: `max_candidates.clamp(1, FAST_SIZING_FALLBACK_BUDGET)` in both `tip_convergence.rs` and `optimizer.rs`; multi-hop fast path returned `best_plan` without checking `continuous_model_maximum_proven`. |
| D | RC-07: CLMM exact-in partial fill masked; AmmConfig decode unvalidated | **CONFIRMED (code) / guard verified** | `clmm.rs` set `consumed_input: amount_in` unconditionally while the walk can stop at the sqrt-price limit with `remaining>0`; `validate_exact_in` requires `consumed == requested`, so masking passed validation. Post-fix logs: full-fill fixtures `consumed_pool == amount_pool, partial=false` (guard does not break normal fills). `ClmmAmmConfig::decode` had no discriminator check and no rate bounds (`FEE_DENOM - fee_rate` underflow at `swap_step.rs:34` for `trade_fee_rate > 1e6`). |
| — | CPMM `split_creator_fee` div-by-zero (RC-07 claim) | **REJECTED** | `floor_div` uses `checked_div(0) → None`; existing test `split_creator_fee(100,0,0)==None` passes in the 15-test cpmm suite. No panic path. |

Note: parallel test threads intermittently interleaved NDJSON lines in the log
file (observed corrupted lines in pre-fix C entries); individual clean lines
were still citable. Instrumentation is test-only evidence, not production logging.

## 3. Fixes applied (Part 1)

1. **RC-04 freshness gate** (`apps/bot/src/scanner/scan_multi/run/quote_workers.rs`):
   `CertifiedImmutableSnapshot` now requires a known `result_quote_slot >=
   latest_update_slot`; missing/older slots fall through to rejection.
   Regression assertions added (99<100 → `None`, `None` slot → `None`).
2. **RC-04 optional-account certification** (`evaluation.rs`): certification key
   set now also includes loaded optional keys present in the quote view
   (`final_optional_keys` filtered by `view.get(key).is_some()`), so expanded
   tick/bin arrays actually consumed by the quote are certified.
3. **RC-02 budget honored** (`crates/arb-strategy/src/optimizer.rs`,
   `graph/tip_convergence.rs`): new `FAST_SIZING_FALLBACK_MAX_BUDGET = 2048`;
   caller budget (0 → 48 default) now clamped to 2048 instead of 48 in both
   fast-path fallbacks. Doc comment corrected.
4. **RC-02 unproven edge** (`tip_convergence.rs`): multi-hop fast path only
   early-returns when `continuous_model_maximum_proven`; unproven roots fall
   through to the bounded fallback search.
5. **RC-07 CLMM partial fill** (`crates/arb-raydium/src/clmm.rs`): exact-in
   fails closed (`ArbError::Protocol`) when consumed pool input != requested
   pool input at the price limit.
6. **RC-07 AmmConfig validation** (`crates/arb-raydium/src/clmm_math/pool_state.rs`):
   Anchor discriminator enforced (`CLMM_AMM_CONFIG_DISC`); `trade_fee_rate < 1_000_000`
   and `protocol_fee_rate + fund_fee_rate <= 1_000_000` enforced (fail-closed decode).

Not changed (deliberately): priority-fee floor policy (B), `require_known_integrity`
in `CaptureContext::from_live` (no live measurement to prove it would not brick
Shadow capture), single-loop `optimizer.rs` best-effort fast path acceptance
(only its budget clamp was fixed; its unproven acceptance mirrors tip_convergence
and is flagged in §7).

## 4. Changed files (this agent, incremental on an already-dirty tree)

- `apps/bot/src/scanner/scan_multi/run/quote_workers.rs` — fix 1 + test + log A
- `apps/bot/src/scanner/scan_multi/evaluation.rs` — fix 2 (file was already dirty with Phase 6–19 work)
- `apps/bot/src/scanner/scan_multi/pricing.rs` — **log B only, no behavior change** (file already dirty)
- `crates/arb-strategy/src/graph/tip_convergence.rs` — fixes 3, 4 + logs C/C2
- `crates/arb-strategy/src/optimizer.rs` — fix 3 (const, clamp, doc)
- `crates/arb-raydium/src/clmm.rs` — fix 5 + log D
- `crates/arb-raydium/src/clmm_math/pool_state.rs` — fix 6

Concurrent external work observed during the session (not by this agent, not
reverted): `crates/arb-strategy/src/graph/topology.rs` (+401 lines, RC-01
round-robin), `graph.rs`, `graph/multi_hop_sizing.rs`, `candidates.rs`, `mod.rs`
(Phase 21 RC-01). One transient compile error in that work self-resolved.

## 5. Verification (post-fix, actual results)

- `cargo test -p bot phase8_certified` → 1 passed (incl. new RC-04 assertions).
- `cargo test -p bot phase5_fee_completeness` → 1 passed.
- `cargo test -p arb-strategy` → 212 + 15 + 1 + 43 passed, 0 failed, 1 ignored.
- `cargo test -p arb-raydium` → 92 passed (final suite shown), 0 failed.
- `cargo clippy -p bot -p arb-strategy -p arb-raydium --all-targets -- -D warnings` → exit 0.
- `cargo fmt --all -- --check` → **FAIL only on concurrent files**
  (`candidates.rs:359,377`, `mod.rs:291` — Phase 21 unformatted edits, not this
  agent's files; my files were formatted via `cargo fmt --all` mid-session).
- Full `cargo test --workspace` post-fix: **not re-run** (baseline 1575 passed
  pre-fix; affected crates re-tested above). Interleaved concurrent edits to
  `topology.rs`/`candidates.rs` during the session make a single whole-workspace
  number unstable until that work lands.

## 6. Hardcoding review

- New: debug log absolute path inside instrumentation blocks (temporary, §8);
  `FAST_SIZING_FALLBACK_MAX_BUDGET=2048` mirrors the existing scanner config cap
  (`MAX_SCAN_MAX_LOAN_SIZE_EVALUATIONS=2048` in `evaluation.rs:7`) — protocol/config
  bound, documented at the const.
- Pre-existing hotspots noted, not changed: `unwrap_or(0)` appears ~150× workspace-wide,
  mostly telemetry/rate-limit counters (sampled: fee/rate/token-bucket paths are
  fail-safe, not fee-assuming-zero). `f64/f32` occurrences are in tests, notifier
  formatting, DAMM-v2 fee decay internals, and `arb-pool-filter` cache — none found
  in execution-decision paths sampled. No secrets printed or edited; `.env` untouched.

## 7. Remaining (Part 2 — not done here)

P0: fee-oracle pre-registration at discovery + floor policy decision (RC-03);
remaining RC-07 adapters — Raydium AMMv4 vault hygiene, Pump fee double-count /
Token-2022 fail-open / impact bps, DLMM `output_transfer_fee` plateau guard;
single-loop optimizer unproven acceptance; `ExactQuoteSpanGuard` success marking.
P1: RC-01 DFS starvation (concurrent Phase 21 work in progress), RC-05 missing
tick/bin PDA recovery classification, RC-06 scheduler drift, RC-09 Orca/PumpSwap
adapters (needs ADR + pinned IDLs), non-WSOL loan mints.
P2: RC-08 recorder JSON keys / `opportunity_id` join.
Validation: 3× Shadow runs (runA curated / runB+runC targeted) per Phase 20
protocol (§8 of remediation plan) — required before any profitability claim.
`require_known_integrity=true` needs a measured Shadow run first.

## 8. Addendum — user verification + cleanup (same day, later)

- User reproduced/verified and pressed proceed. The four `// #region agent log`
  instrumentation blocks were already absent from the tree (removed during the
  concurrent Phase 21 work); verified by search: no `66798e`/`agent log` remains
  in any `.rs` file. Session log file `.cursor/debug-66798e.log` deleted.
- Three minimal compile fixes to concurrent Phase 21 edits (intent-preserving,
  disclosed): `scheduler.rs` cast-precedence parentheses in the 3-hop budget
  comparison; `evaluation.rs` `MeteoraDlmmAdapter::mainnet(0).and_then(...)` so
  `decode_lb_pair` is called on the adapter, not the `Result`; scheduler test
  `requeue(*dispatch)` unboxing. One stale expectation updated in
  `arb-strategy/src/lib.rs`: congestion "low" scenario now expects
  `sample_floored_to_fallback` (matching the Phase 21 P0-4 floor labeling
  implemented in the same file).
- Final verification after cleanup: `cargo fmt --all -- --check` → exit 0;
  `cargo test -p arb-strategy -p arb-raydium` → all suites passed (215 lib tests
  in arb-strategy); `cargo test -p bot phase8_certified` → passed;
  `cargo clippy -p bot -p arb-strategy -p arb-raydium --all-targets -- -D warnings`
  → exit 0. Full-workspace test/clippy were not re-run after cleanup because the
  tree contains concurrent in-progress Phase 21 edits outside this scope.

## 9. Safety posture

Shadow only throughout: no signing, no broadcast, no live keys, no `.env` edits,
no commits. Debug instrumentation (session 66798e) was removed after user
confirmation (see §8 addendum).
