# Engines Review — SOLANA-HFT vs solana-info (2026-12-24)

Baseline for the Shadow-only completion pass. Authorities, strongest first:
deployed program behavior and pinned SDK/IDL > official docs > `solana-info`
synthesis (`docs/FLASHLOAN-ARBITRAGE-MODERN-PLAN-2026-12-24.md`,
`PROFIT-ACCOUNTING-SPEC.md`, `DYNAMIC-BORROW-OPTIMIZER.md`,
`TRANSACTION-V1-VERIFICATION.md`, `DLMM-FEE-DECAY-RESEARCH.md`,
`ARCHITECTURE-AUDIT.md`) > local models. When docs and code disagree, code
wins and the doc is corrected (plan §7 items A6/A7/S1–S5).

Baseline state (observed this session):

- Branch `feat/unlimited-sizing-no-loss-caps-mainnet-block-20261222` at
  `078a027`, 42 dirty files (+3125/−1639) plus untracked artifacts; both
  deletions (`apps/bot/src/geyser_impl.rs`,
  `apps/bot/src/yellowstone_grpc.rs`) preserved untouched by this review.
- `cargo test --workspace --locked`: PASS (exit 0).
- `cargo fmt --all -- --check`: FAIL on pre-existing dirty file
  `apps/bot/examples/probe.rs` only in the sampled diff; not mass-reformatted.
- No `unsafe` blocks in `crates/**/src` (production grep clean).
- Workspace pins: DLMM `commons` rev `1532e54` (matches KB gap analysis),
  `klend-interface` rev `c3258aa`; Kamino fee parity was verified against
  `686913e` (`KNOWN_ISSUES.md` V-007) — the `calculate_flash_loan_fees`
  entry is byte-identical between the two pinned checkouts. Full-reserve
  diff between pins: NOT done (honest residual).

## Engine verdicts

| Engine | Verdict | Evidence / remaining work |
|---|---|---|
| `arb-math` | PASS | Checked integer API (`mul_div_floor/ceil`, SF60, U256, `isqrt`); `f64` only in a test fixture. No change. |
| `arb-protocol-interface` + `arb-types` | PASS with 1 hardening | `ProtocolQuote` carries gross/net fee fields, transfer fees, creator fee, provenance. `FeeLedger::total_for` used unchecked `sum()` — hardened to saturating accumulation this pass. Embedded-vs-external fee semantics are documented on `FeeComponent`/`ArbPlan` (no `already_deducted` flag field; adding one would churn serde across dirty files for no semantic gain). |
| `arb-config` | PASS (code), docs FAIL | Mainnet-live hard-rejected even fully armed (tests at `lib.rs:1793,2077,2131,2648`); `UNLIMITED_CAP = u64::MAX` defaults for notional/loss fields. `MAINNET_READINESS.md` contradicts both — corrected this pass. |
| `arb-meteora-dlmm` | PASS (exact-in), gaps documented | Quote via pinned `commons`; partial fill rejects (`amount_left == 0`); unknown `collect_fee_mode` rejects. Exact-out absent from the whole trait (exact-in-only workspace contract) — recorded as explicit limitation, not implemented (inverting exact-in is unsafe per KB). On-chain parity at this pin remains UNVERIFIED (gap analysis #6). |
| `arb-damm-v2` | PASS | Local port with pinned cp-amm provenance; B→A rate uses full `2^128` price (no `/2^64` truncation analogue of the lab bug). Differential vectors exist in `tests/fixtures.rs`. |
| `arb-raydium` CPMM/CLMM | PASS (conservative) | Separate denominators; CLMM ticks with limit orders reject on the snapshot (`golden_limit_order_tick_is_rejected_on_the_same_snapshot`) — maker-fill is NOT modeled live, matching solana-info's conservative stance. Enabling it needs a simulation differential (out of this pass). |
| `arb-raydium-amm-v4`, `arb-raydium-stable`, `arb-meteora-damm-v1`, `arb-meteora-dlmm-pro`, `arb-pump` | IMPLEMENTED ports | Each carries pinned-source headers and fail-closed scope limits (e.g. DAMM v1 constant-product only, partner-fee must be zero; Stable `UNVERIFIED_INTEGER` floors + simulation gate). Not stubs. AMMv4/Stable integer rounding remains simulation-gated. |
| `arb-kamino-klend` | PASS | U68F60 fee (min 1, round-half-away, `BorrowTooSmall` guard) bit-identical to pinned source (V-007). `lending_market_authority` is derived directly — no silent fallback to the market key (the probe bug does not exist here). |
| `arb-ingestion` | PASS | WebSocket subscriptions request `CommitmentConfig::confirmed()` (`data_feed.rs:905,1003`). Yellowstone/Geyser is an opt-in feature off the production quote path. |
| `arb-state` | PASS | Slot-lag suppression only for byte-identical digests (V-006); incoherent spread rejects. |
| `arb-provider` | PASS | Typed 429/`Retry-After`, quota manager, single-attempt `sendTransaction` with no blind retry (O-001/F-005/F-006/F-007 fixed and regression-tested). |
| `arb-strategy` graph/optimizer | PASS with test addition | Bellman sizing budget/clamps verified (V-001); dynamic-tip fixed-point bounded (V-002). Flash fee is deducted exactly once via `gross_edge = gross + fee` → `net_profit_waterfall` (`lib.rs:437-447`, mirrored in `graph.rs:457`) — the lab A1 double-subtraction does not exist here; an explicit plan-level regression test is added this pass. |
| `arb-strategy` costs/risk | PASS | Oracle freshness/confidence gates, WSOL identity, unknown valuation = reject/`None` (`convert_loan_raw_to_lamports`); ATA rent is a ledger account. Non-WSOL valuation without reserve price/env ratio rejects (L-002, carried). |
| `arb-executor` loop_eval | PASS | `profitable` requires `net > 0 && net >= min_net_profit_raw` (`loop_eval.rs:444-446`) and EV gate ANDs on top (`:460`) — the lab A2 missing-gate does not exist here. |
| `arb-executor` v1_priority | PASS | V1 fee is an absolute landed-total percentile; CU limit deliberately not an input (no legacy per-CU derivation — lab A4 analogue absent). |
| `arb-tx` | PASS | `borrow_index = u8::try_from(instructions.len())` in both composers (`lib.rs:1060,1275`) — no truncation (lab `as u8` analogue absent); tip-shift regressions exist for 2-hop and multi-hop. |
| `apps/bot` scanner | PASS (caches/funnel), gates open | FIFO `VecDeque` eviction in both bounded caches with regression tests (`snapshot.rs:834`, `evaluation.rs:170`); `discovery_funnel_counts` signature + near-miss test present. Subscription-coverage, queue-latency and Devnet-smoke gates in `SCANNER_RELIABILITY_TODO.md` remain unchecked — they need live artifacts, not code edits, and are NOT checked off. |
| DW-B fee-decay (new) | COMPLETE (shadow-only) | `arb-strategy/src/fee_decay.rs`: 3-regime volatility-reference decay per KB `04-dynamic-fees.md` (negative elapsed rejects, unlike the probe's saturating clamp), projected total-fee scheduling, shadow watchlist with any-leg eviction. Scheduling only — never a quote; executable fee always comes from a fresh adapter requote. No live trigger evidence (carried from solana-info research). |
| Split routing | DIAGNOSTIC ONLY (decision recorded) | No split-route tx wiring exists in either repo. This pass records the decision explicitly: remain diagnostic until a dedicated design covers doubled account/CU costs; no support claimed. |
| JIT / liquidation / new lenders | ABSENT (by design) | No code, no design claims. Future work only. |

## Doc-vs-code contradictions corrected this pass

- `MAINNET_READINESS.md`: activation gate omitted the hard mainnet-live
  block; rows 12–14 described daily-loss/notional as enforced positive
  caps. Rewritten to match `validate_live_execution_gate` and
  `UNLIMITED_CAP` semantics.
- `KNOWN_ISSUES.md`: this review appended (O-002 recorded-and-resolved
  items, L-005 DW-B evidence gap).
- `SCANNER_RELIABILITY_TODO.md`: no boxes checked without live evidence;
  a pointer to this matrix added.

## Explicitly not verified (honest residuals)

1. DLMM quote parity against the deployed program at pin `1532e54` (needs
   LiteSVM/simulation differential; SDK's own `.so` test was not run here).
2. CLMM maker-fill economics and AMMv4/Stable exact integer rounding
   (simulation differentials required before enabling).
3. Any live profitable route in this pass: quote→build→simulate for a real
   positive candidate remains unexercised live (solana-info bounded runs
   found zero; HFT Devnet proof is historical/current-branch 2026-12-22,
   not re-run here because this pass is Shadow-only).
4. Hot-path p99 under production WS load (L-003), subscription ACK
   coverage on a live soak, and the ≥7-day Shadow soak itself.
5. `p_land`/tip model calibration — uncalibrated heuristic, not measured
   landing statistics.
