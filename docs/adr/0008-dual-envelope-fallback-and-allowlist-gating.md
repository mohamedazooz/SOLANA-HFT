# ADR 0008: Dual-Envelope Tip-Free RPC Fallback and Unified Allowlist / Live-Eligibility Gating

- Status: Accepted
- Date: 2026-12-29

## Context

Three structural gaps were identified during the Track A architectural audit:

1. **Jito-to-RPC Fallback Tip Leak (`crates/arb-executor/src/lib.rs`)**:
   When `JitoBundleDispatcher::dispatch` fails, `Executor::execute` fell back to
   `submitter.submit_signed_wire` using the same signed wire carrying the Jito
   tip `SystemProgram::Transfer`. On a non-Jito leader or public mempool path,
   this leaks the tip without bundle revert protection. However, simply building
   a second tip-free envelope produces a **different transaction signature**,
   creating a double-execution risk if the Jito dispatch failure was an
   ambiguous network timeout after write.
2. **Unenforced `AdapterVerificationStatus::is_live_eligible()` (`crates/arb-protocol-interface/src/lib.rs`)**:
   `MultiDexRouter` did not expose per-pool adapter verification status, and
   `Executor::execute` did not enforce `is_live_eligible()` on `LiveSubmit`.
3. **Policy Divergence Between `arb-pool-filter` and DEX Adapters**:
   `static_gate::evaluate_static` rejects `PermanentDelegate`,
   `ConfidentialTransferMint`, and un-allowlisted active `TransferHook` mints,
   whereas several DEX adapters permitted them and `arb-pool-filter` was not
   wired into the live bot cycle or scanner filter gate. Additionally,
   `hot_gate.rs` omitted intermediate `output_fee_bps` deductions.

## Decision

1. **Dual-Envelope Tip-Free RPC Fallback with Deterministic-Only Gate**:
   - `Executor::execute` accepts an optional tip-free fallback envelope
     (`FallbackEnvelope<'a>`) constructed alongside the Jito bundle envelope in
     `engine/cycle.rs` and `engine/multihop.rs` when a bundle dispatcher is
     configured.
   - `JitoBundleDispatcher::dispatch` failure classification separates
     deterministic pre-acceptance rejections (local `JitoRateLimiter`, missing
     `BamDbi` configuration, explicit HTTP 4xx/429 or JSON-RPC rejection before
     bundle acceptance) from ambiguous inflight/network timeouts.
   - Only deterministic pre-acceptance rejections fall back to the tip-free
     `FallbackEnvelope`, which records its distinct signature in
     `SubmissionIntentSink::before_dispatch` immediately before
     `submit_signed_wire`. Ambiguous timeouts **fail closed** without submitting a
     second signature.
2. **Runtime `LiveSubmit` Eligibility Gate via `MultiDexRouter`**:
   - `MultiDexRouter` exposes `pool_verification_status(&self, program_id: &Pubkey)`
     to report the `AdapterVerificationStatus` of each pool's adapter.
   - `Executor::execute` enforces `is_live_eligible()` for every participating
     pool **only when `ExecutionPolicy::decide()` returns `LandingDecision::LiveSubmit`**.
     `Shadow` / `SimulateOnly` execution continues to work for `Unverified` and
     `ReferenceTested` adapters so simulation and dry-run diagnostics remain
     operational.
3. **Unified Token-2022 & Mint/Reserve Allowlists**:
   - `static_gate::evaluate_static` and `hot_gate::evaluate_hot_route` (with
     intermediate `output_fee_bps` and `maximum_fee` fixes) are wired into
     `scan_multi` and `apps/bot`.
   - DEX adapters (`arb-meteora-dlmm`, `arb-raydium`, `arb-damm-v2`,
     `arb-meteora-dlmm-pro`) align with `static_gate` allowlist invariants:
     `PermanentDelegate` and `ConfidentialTransferMint` are rejected by default,
     and active `TransferHook` mints require explicit allowlist approval.

## Consequences

- Prevents Jito tip leakage on deterministic fallback while preserving strict
  single-execution guarantees against ambiguous network timeouts.
- Prevents unverified adapters from reaching `LiveSubmit` without blocking
  `Shadow` / `SimulateOnly` development and probing.
- Eliminates Token-2022 policy drift between `arb-pool-filter` and individual
  DEX adapters.
