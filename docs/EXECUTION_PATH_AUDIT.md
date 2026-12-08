# Execution Path Audit

Scope: single authoritative execution pipeline with an unbypassable admission
capability and TOCTOU closure. All references are to the current PR branch.

## 1. Authoritative pipeline (2-hop)

`Engine::run_once` (crates/arb-executor/src/engine.rs:397)
→ `evaluate_loop_opportunity` (coherent view → sizing → pricing)
→ `seal_for_execution` (engine.rs:584, dynamic priority + dynamic tip + Measured CU mode)
→ `Executor::execute` (crates/arb-executor/src/lib.rs:598):
  1. `admit_for_execution` (lib.rs:610) — full risk admission **plus** issuance of
     the `AdmittedExecution` capability bound to the exact final message hash.
  2. Blockhash landing-window margin (lib.rs:620).
  3. Simulation with fail-closed measured-CU invariant (lib.rs:636).
  4. `ExecutionPolicy::decide()` mode ladder (lib.rs:644).
  5. `SignerPolicy::validate` (lib.rs:652) — program/tip/fee allowlists.
  6. TOCTOU verify + signing + submission (lib.rs:656–679).

Multi-hop: `run_once_multi_hop` (engine.rs:769) → `admit_multi_hop`
(crates/arb-strategy/src/risk.rs:556) **before** `compose_multi_hop_flash_arb`
(pre-composition gate on the full-cost, tip-repriced plan) → seal → `execute()`,
which re-admits the execution shim through the same `admit_for_execution` path.
The double admission is intentional TOCTOU defense: the plan is revalidated
against a fresh gate after final composition.

## 2. `AdmittedExecution` capability (crates/arb-strategy/src/risk.rs:299)

- Private fields; `pub(crate) fn new` (risk.rs:311). Only `RiskGate` (same
  module) can construct one — an admission bypass is a compile-time error for
  any code outside `arb_strategy::risk`.
- Bindings recorded at admission:
  - `message_hash`: hash of `sealed.unsigned_wire()` (the exact final bytes).
  - `plan_fingerprint`: FNV-1a 64 over pool_a/pool_b, loan_amount,
    total_repayment, net_profit_raw, gross_profit_raw, cost_lamports,
    provenance.slot (risk.rs:357).
  - `snapshot_slot`: view clock slot.
  - `fee_ledger_total_lamports`: lamport-denominated ledger total.
- `verify_message_hash` (risk.rs:344) recomputes the hash from the final bytes
  immediately before signing and fails closed with
  `RiskRejection::TransactionConstraints` on any mismatch (lib.rs:616, 656, 672).

## 3. Signing/transport interfaces require the capability

`Submitter` (lib.rs:38): `signed_wire(&self, admitted: &AdmittedExecution, sealed)`,
`submit(admitted, sealed)`, `submit_signed_wire(admitted, sealed, wire_b64)`.
Implementations: `KeypairSubmitter` (apps/bot/src/transports.rs:207),
`CountingSubmitter` (engine.rs), `MockSubmitter` (lib.rs tests). No caller can
obtain signed bytes without possessing an admitted capability.

## 4. Signing/submission call-site inventory (verified by grep + call trace)

- `signed_wire`/`submit_signed_wire` production calls: only inside
  `Executor::execute` (lib.rs:657, 673, 678), all behind
  `LandingDecision::LiveSubmit` + signer policy + capability verification.
- `signed_wire_base64` (real signing material): production caller is
  `KeypairSubmitter::signed_wire` only; scanner uses `unsigned_wire_base64`
  exclusively (simulation only).
- `JitoBundleDispatcher::dispatch` receives already-verified, already-signed
  bytes from `execute` (lib.rs:658); it cannot mint transactions.
- `Scope decision (deliberate)`: `BundleDispatcher::dispatch` keeps its
  `tx_b64` signature because it is reachable only from `execute` and its
  direct-call unit tests construct inputs from the same `execute` pipeline.

## 5. Scanner separation (read-only, verified)

`apps/bot/src/scanner/scan_multi/*` contains no `Submitter`, no `KeypairV1`
signing use, and only `unsigned_wire_base64` for simulation; evaluation output
is JSON reporting with `"transaction_submitted": false` flags. Opportunity
discovery never obtains a signing or transport capability.

## 6. TOCTOU checklist (Phase 1.4)

| Revalidation | Where |
|---|---|
| Kill switch | `admit_with_staleness_limit` (risk.rs:327) + `run_once_multi_hop` (engine.rs:777) |
| Coherence / slot skew | `view.coherent` (risk.rs:335) |
| Slot freshness | staleness check (risk.rs:336) |
| Fee ledger caps | priority/tip caps (risk.rs:575) |
| Net profit after all costs | risk.rs:593 |
| Final message fingerprint | `verify_message_hash` before every signing call |

## 7. NOT VERIFIED / deferred

- **Config-version binding on the capability**: `RiskConfig` has no version
  field today; the capability binds plan/snapshot/message/ledger but not a
  configuration version. Adding a config epoch is deferred until a
  configuration-reload mechanism exists (none is currently in the hot path;
  config is immutable after startup).
- **Compile-fail tests** for capability construction: enforced by `pub(crate)`
  visibility rather than a trybuild harness (no trybuild dependency in the
  workspace; adding one is not justified by measured benefit).
