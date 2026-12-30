# SOLANA-HFT — Remaining Risks

**Baseline Commit:** `6b64322082d26fb63bef8afc7a4b7141a67f1d23`
**Date:** 2026-12-27
**Purpose:** Document all outstanding P0-P3 risks that block declaration of READY FOR REVIEW.

---

## P0 / Critical Risks

| ID | Risk | File/Function | Status | Resolution Required |
|---|---|---|---|---|
| **R-001** | Optimizer may claim global optimality without exhaustive domain coverage | `crates/arb-strategy/src/optimizer.rs:256` | **Open** | Document that `globally_optimal` is false when boundary coverage incomplete; ensure test oracle validates against exhaustive enumeration for small domains |
| **R-002** | Binary search in `map_depth_boundary_to_loan` assumes monotonic feasibility | `crates/arb-strategy/src/graph/depth_sizing.rs:124` | **Open** | Replace with bounded linear scan over seed neighborhood when unimodality unverified; add `boundaries_unsupported` flag |
| **R-003** | Non-WSOL loan valuation requires external oracle or WSOL-bridge fallback | `crates/arb-kamino-klend/src/lib.rs` / `apps/bot/src/scanner/pricing.rs` | **Open** | Implement LOAN_MINT_RAW_PER_LAMPORT env ratio or fail-closed with `UnknownFeeInput`; currently documented limitation L-002 |
| **R-004** | Stale RPC data fallback for execution decisions (never implemented, but risk exists) | Multiple crates | **Open** | Enforce: every opportunity must reference a verifiable snapshot; never fall back to stale RPC data; add assertions or documentation |

---

## P1 / Core Functionality Risks

| ID | Risk | File/Function | Status | Resolution Required |
|---|---|---|---|---|
| **R-005** | Depth sizing binary search may produce incorrect loan amounts on DLMM bin boundaries | `crates/arb-strategy/src/graph/depth_sizing.rs:124` | **Open** | When monotonicity cannot be established, use linear scan over [seed-N, seed+N]; mark `depth_boundary_mapping_rejections` in Bellman report |
| **R-006** | Profitable routes may be discarded if landing EV score is non-positive | `crates/arb-executor/src/engine/multihop.rs:386` | **Open** | Document that ranking score is advisory only; RiskGate is authoritative admission gate; consider separating EV score for observability |
| **R-007** | Clippy warnings (17 errors) across `apps/bot/src/` | `apps/bot/src/` | **Open** | Address `clippy::type-complexity` in `discovery.rs`; `clippy::explicit_auto_deref` in `run/entry.rs`; dead-code in `universe.rs` |
| **R-008** | Hot-path p99 latency unmeasured under production WS load | `docs/KNOWN_LIMITATIONS.md` | **Open** | Implement benchmark harness; measure actual p99 latency; currently L-003 limitation |
| **R-009** | Multi-hop 3..=6 hop live submission requires all intermediate ATAs | `apps/bot/src/scanner/scan_multi/run/entry.rs` | **Open** | Missing accounts fail closed at engine admission and scanner simulation prerequisites; documented L-001 |

---

## P2 / Performance / Reliability Risks

| ID | Risk | File/Function | Status | Resolution Required |
|---|---|---|---|---|
| **R-010** | Analytical fast path neighbor quotes may differ from exact quotes by >2 raw units | `crates/arb-strategy/src/optimizer.rs:589-698` | **Open** | Document error bounds; evaluate neighbor amounts (root ± 0..±4) to absorb rounding offset; ensure analytical result never used by itself |
| **R-011** | Cumulative rounding error across n operations ≤ n raw units (worst case) | Throughout financial paths | **Open** | Document rounding conventions; mitigate by neighbor evaluation; never mix raw/human-readable units |
| **R-012** | Provider quota exhaustion may silently drop WS subscriptions | `crates/arb-provider/src/quota_manager.rs` | **Open** | QuotaManager with 20% safety margin; conservative assumption policy (1 req/s unknown); backoff jitter; monitor `provider_quotas` metrics |
| **R-013** | Adaptive budget may be insufficient for domains with narrow profitable regions | `crates/arb-strategy/src/optimizer.rs:1316-1328` | **Open** | When `single_segment_verified_unimodal = false`, refinement budget may miss narrow regions; document that result is best-effort, not globally optimal |
| **R-014** | Token-2022 transfer-hook extensions may cause silent quote failures | `crates/arb-strategy/src/optimizer.rs:46-74` | **Open** | `is_size_invariant_quote_error` handles known extensions; unrecognized extensions → quote infeasible, counted as infeasible; not a correctness bug but may reduce candidate set |

---

## P3 / Maintainability Risks

| ID | Risk | File/Function | Status | Resolution Required |
|---|---|---|---|---|
| **R-015** | 17 clippy lints across `apps/bot/src/` | `apps/bot/src/` | **Open** | Address `type-complexity` in `discovery.rs:9,382,402,1984,1994`; `explicit_auto_deref` in `run/entry.rs:1394`; dead-code in `universe.rs:1325,1416,1541,1569` |
| **R-016** | Doc comments out of sync with code (post-refactor) | Various | **Open** | Verify all module splits tracked; `run.rs to run/` refactor may have old test references; investigate Architecture Boundaries CI failure |
| **R-017** | Dead-code warnings in `universe.rs` (9 functions/methods) | `apps/bot/src/universe.rs` | **Open** | Verify usage; either use functions or add `#[allow(dead_code)]` with justification |
| **R-018** | Architecture boundaries CI failure (investigation needed) | `scripts/check_layer_boundaries.py` | **Open** | Investigate `python3 scripts/check_layer_boundaries.py /tmp/cargo-metadata.json` failures; fix test architecture rather than reverting valid module split |
| **R-019** | Devnet smoke test may fail due to RPC rate limiting | `.github/workflows/devnet-smoke.yml` | **Open** | WS shard limits; quota enforcement; may need `SCAN_WS_SHARD_SIZE: "1000"` and `WS_SUBSCRIBE_CONCURRENCY: "1"` configs |

---

## Critical Unresolved Questions

| Question | Impact | Related Files |
|---|---|---|
| **Q-001:** Can the optimizer guarantee global optimality when `single_segment_verified_unimodal = false`? | P1 — affects trust in borrow amount selection | `optimizer.rs:1244-1256, 1316-1328` |
| **Q-002:** Is the binary search in `map_depth_boundary_to_loan` safe for DLMM bin boundaries? | P1 — affects loan amount correctness across bin boundaries | `depth_sizing.rs:124-183` |
| **Q-003:** What is the actual p99 latency under production WS load? | P2 — performance target unverified | Throughout pipeline; `L-003` limitation |
| **Q-004:** Are all protocol adapters verified against on-chain or SDK behavior? | P4 — adapter correctness | All adapters; see `PROTOCOL_ADAPTER_VALIDATION.md` |
| **Q-005:** Has the Devnet smoke test CI ever passed fully? | P3 — CI health | `devnet-smoke.yml`; inventory export dependency |

**Resolution Plan:** All critical P0 and P1 issues must be resolved before declaring branch READY FOR REVIEW. P2 and P3 items should be addressed or explicitly documented as acceptable risks. No new protocols should be added until existing adapter correctness requirements pass.

---