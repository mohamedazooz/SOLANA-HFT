# SOLANA-HFT — Full Protocol Verification & Profit Accounting, Part 1 (Phases 0–8)

Date: 2026-12-29 · Branch: `audit/main-engineering-hardening` · HEAD at start: `d73c1b3`, then concurrent session committed `31d2240` during audit (work preserved, stacked on top per user decision)
Safety posture (unchanged, verified from `.env` keys only): `APP_MODE=shadow`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SCAN_SIMULATE=1`. No signing, no broadcast, no commit/push by this task.

**Locked scope (user answers):** Part 1 first (Phases 0–8 + fixes/tests), Part 2 later (shadow run + composition + `simulateTransaction`). Stack on dirty tree with backups. Jito handled by code guard, not `.env` edits. Kamino live read-only allowed. Shadow (Part 2) starts from targeted inventory, then staged expansion.

## 1. Executive summary

The core profit waterfall is sound: no double deduction of Kamino, network, priority, or Jito costs, and DEX/protocol/creator/transfer fees are not deducted twice. Two real defects were found and fixed in the scanner fee path:

1. **Jito shadow guard (fixed):** `external_costs()` read raw `JITO_BUNDLE_ENABLED` (currently `true` in `.env`). With no profit-bps and fixed tip 0, that produced `tip_configured=false` → every route `costs_complete=false` (`jito_tip_not_explicitly_configured`) — a false-negative factory in shadow; with profit-bps set it would have modeled a tip in shadow. Fixed with `jito_bundle_effective()` requiring production/canary + live-submit + non-shadow profile.
2. **Priority-fee writable set (fixed):** only route pool accounts were passed to `getRecentPrioritizationFees`. The composed transaction also write-locks Kamino reserve/lending-market/mint/vaults. The set now includes `FlashLoanSource::required_accounts(reserve)` + loan mint, deduplicated, and the count is reported per evaluation.

Kamino live verification (read-only, finalized slot 487445163): the three reserves probed — including the main WSOL reserve `4oigbthMAgjTMPyw8dBxhxU59YMtvNDHqhpR3W4HAzBM` — have `flash_loan_fee_sf = 0` on-chain today. The configured local floor `MIN_FLASH_LOAN_FEE_SF=11529215046068` (≈0.001%, already in `.env` and wired in scanner + bootstrap) therefore governs modeled fees: `effective = max(live=0, floor)`. The on-chain repay instruction carries principal only; the program assesses the actual fee (0 today), so the floor is profitability-conservative, never inflates the on-chain transfer.

No positive candidate was proven in Part 1 (that requires the Part 2 shadow run). **Final status: `READY_FOR_SHADOW`** (Part 2), not `READY_FOR_SIMULATION`.

## 2. Verified protocol sources

| Claim | Official source | What it proves | Code matches? |
|---|---|---|---|
| Base fee = billed signatures × lamports/signature (5000 today, incl. precompile signatures); charged on failure too | Solana "Fee Structure" docs (solana.com/developers/docs/core/fees/fee-structure), ©2026 | `calculate_fee_details`: signature_count × lamports_per_signature | Yes — `arb_strategy::base_fee_lamports(lamports_per_signature, billed_signature_count)`; scanner passes billed=1 (single signer, no precompiles) |
| Legacy/V0 priority = `ceil(price × CU_limit / 1e6)`; **V1 = absolute lamports total**, no multiplication | Solana Fee Structure + Transaction Landing docs | V1 must never re-multiply a total by CU | Yes — `legacy_priority_fee_lamports` vs `v1_total_from_cu_price_samples` (only converts per-CU market samples to a V1 total, labeled `sample_converted`) |
| `getRecentPrioritizationFees`: ≤128 writable accounts, ≤150 slots cached, values micro-lamports/CU | Solana RPC docs (getrecentprioritizationfees) | Writable filter = txs locking **all** supplied accounts writable | Partially → fixed: set now includes Kamino accounts; still not the full composed tx set (ATA/token accounts excluded — see Risks) |
| Kamino flash fee: **Exclusive**, `fee = amount × flash_loan_fee_sf`, min 1 unit, `to_round()` (half away from zero), referral = floor(fee × bps/10⁴) iff referrer present, protocol = fee − referral; `u64::MAX` disables | `Kamino-Finance/klend` @ `c8043038` `programs/klend/src/state/reserve.rs` `calculate_fees`/`calculate_flash_loan_fees`; `lending_operations.rs`; SDK `reserve.ts` @ klend-sdk 5.10.2 (same math, always Exclusive) | Workspace pins klend-interface rev `c3258aaab68c1820fb0e34cab33d0d5e09ebf118`; local transcription test at that rev passes | Yes — `arb-kamino-klend::calculate_origination_fee` (no-referrer path, correct for this adapter since referrer accounts are `None` in builder) |
| Jito bundles: ≤5 txs, atomic all-or-nothing, min tip 1000 lamports, `getTipAccounts` (8), `tip_floor` market endpoint | Jito docs (docs.jito.wtf/bundles, /lowlatencytxnsend), updated Dec 2026 | Tip is conditional on bundle submission; floors are runtime/market data, not constants | Scanner now models tip only when bundle submission is authorized (guard); dynamic tip still profit-share/fixed policy, not `tip_floor`-driven (Part 2 item) |
| Token-2022 transfer fee: `ceil(amount × bps/10⁴)` capped at `maximum_fee`, subtracted from received; epoch-dependent older/newer fee | Solana Token Extensions "Transfer Fees" docs + SPL source | Direction matters (input vs output transfer) | Yes — `arb_strategy::costs::token2022_transfer_fee_ceil` + per-adapter `input/output_transfer_fee` fields with epoch-fee selection |

Research limitation (honest): Context.dev search MCP failed (`results` schema error); research used built-in WebSearch against official docs + GitHub source. Commit SHAs above are for `klend` upstream `c8043038` (read via GitHub) vs workspace-pinned `c3258aa` (local checkout used for offsets/tests) — fee math identical in both; the local transcription test pins `c3258aa`.

## 3. Fee accounting audit (Phase 2)

Path traced: `FlashLoanTerms.origination_fee` → `ArbPlan/MultiHopArbPlan.gross_profit_raw (= final_out − principal − origination_fee)` → `gross_edge_raw() = gross_profit_raw + origination_fee` → `net_profit_waterfall(gross_edge, flash_fee, external_loan_raw)` → `net_profit_raw`; `FeeSnapshot→ExternalCosts` (base+priority+tip converted **ceiling** into loan units); `FeeLedger` (observability only for swap fees, lamport entries rebuilt on reprice via `retain_non_lamport_denominated` so repeated repricing cannot double-count).

Verified, each counted exactly once: Kamino fee (in `total_repayment` and again only as the waterfall's explicit stage — algebraically identical, not double-subtracted: `net = gross_edge − flash − external`); network base (per-signature); priority (V1 absolute); Jito tip (only via snapshot, rejected if tip>0 while bundle disabled — `FeeSnapshot::v1`); DEX fees (inside `amount_out`); protocol fee (subset of gross trade fee — `gross_trade_fee() = fee + protocol_fee` is reporting-only, never debited); creator fee (disjoint, denominated by `creator_fee_mint`, validated side-consistency in `validate_exact_in`); Token-2022 input/output transfer fees (per direction, minted correctly); fee-mint mixing (rejected when fee/creator mint is neither input nor output); profit floor (`effective_min_net_profit_raw` is a threshold, never subtracted). Double-entry journal (`build_double_entry_journal`) balances per unit with ATA rent as a separate asset account.

Known approximation (documented in code, classification-label only): when a non-WSOL loan has no valuation ratio, `jito_tip_loan_raw` defaults to 0 for the after-network stage label; amounts themselves still fail closed via `conversion_complete=false`.

## 4. Kamino reserve fee verification (Phase 3) — live, read-only

Method: `getSlot` + `getAccountInfo` (finalized) via the configured primary RPC (URL never printed); `flash_loan_fee_sf` decoded at byte offset 4904 derived from the pinned `klend-interface` `Reserve` layout (8624-byte accounts confirmed; mint/decimals/status cross-checked).

| Reserve | Mint | Slot | status/emergency | available_raw | live flash_loan_fee_sf | live % |
|---|---|---|---|---|---|---|
| `9GJ9GBRwCp4pHmWrQ43L5xpc9Vykg7jnfwcFGN8FoHYu` | USDC `EPjFWdd5...Dt1v` (6 dp) | 487445163 | 0/0 Active | 1,210,520,363,295 | **0** | 0% |
| `4oigbthMAgjTMPyw8dBxhxU59YMtvNDHqhpR3W4HAzBM` | WSOL (9 dp) | 487445163 | 0/0 Active | 8,772,004,185,734 | **0** | 0% |
| `EVbyPKrHG6WBfm4dLxLMJpUDY43cCAcHSpV3KYjKsktW` | JitoSOL `J1toso...GnCPn` (9 dp) | 487445163 | 0/0 Active | 732,580,709,327,968 | **0** | 0% |

A fourth reserve from a prior artifact transcript failed base58 transcription on my side (`Invalid pubkey`) — unresolved, not an RPC/chain result. Local floor in `.env`: `MIN_FLASH_LOAN_FEE_SF=11529215046068` (≈0.001% of 2⁶⁰) ⇒ modeled `effective_fee_sf = 11529215046068`, `fee_source=local_conservative_floor` (scanner already labels live-vs-floor source per evaluation). Fee examples at floor: principal 0.1 SOL (1e8 raw) → modeled fee ≈ round-half-away(max(1e8×11529215046068/2⁶⁰, 1)) = 1,001 raw. `fee_calculation_verified=true` for arithmetic (independent transcription test, rev `c3258aa`); live-rate freshness is per-snapshot only.

## 5. Per-DEX adapter verification matrix (Phase 4)

`ProtocolQuote` semantics (all adapters): `amount_out` is net (after output-side protocol-native + transfer fees); `fee` = non-protocol share; `protocol_fee` ⊂ gross trade fee; `creator_fee` disjoint with explicit mint/side; unknown fee state must reject.

| Adapter | Verification status (code) | Fee semantics verified | Creator fee |
|---|---|---|---|
| Meteora DLMM (`lb_clmm`) | `Unverified` (default, no override) | Total fee rate = base+variable (volatility accumulator, timestamp-aware); `non_protocol_fee = total − protocol` checked; bin traversal tests pass | 0 hardcoded — classic DLMM has no creator bucket (protocol split only) |
| Meteora DLMM-Pro | `ReferenceTested` | Differential test suite exists; not live-eligible by design | 0 |
| Meteora DAMM v2 (cp-amm) | `Unverified` (default) | Base fee modes (rate-limiter/time-linear) + dynamic; `split_lp_and_protocol` (protocol rounds down, LP remainder); fees_on_input derived from `collect_fee_mode`; referral accounts supported in builder (`None` sentinel when absent) | 0 with documented rationale (no creator bucket in `PoolFeesStruct` split: claiming/compounding/protocol/referral). **Unresolved:** referral-share reporting lumps referral into `fee` when a referrer is used — total gross fee still correct, split label only |
| Meteora DAMM v1 | `ReferenceTested` | Differential suite passes | 0 |
| Raydium CPMM | `Unverified` (default) | Trade-fee split implemented; exact-in tests pass | **Implemented**: `split_creator_fee` port, input/output side by `creator_fee_on` + `enable_creator_fee`, reported with mint/side (lines ~845–931, cpmm.rs) |
| Raydium CLMM | `Unverified` (default) | AmmConfig fee tiers, tick-array walk; tests pass | 0 — no creator-fee config in this program version (verify per-pool config in Part 2 if new configs appear) |
| Raydium AMM v4 | `ReferenceTested` | Differential suite passes | 0 (AMM v4 has no creator fee) |
| Raydium Stable | `Unverified` (explicit const) | Tests pass; gate intentionally held | 0 |
| Pump | `Unverified` (default) | — | — (not re-audited line-by-line in Part 1) |
| **Orca Whirlpools** | **Not implemented** — no Orca adapter crate exists in this workspace (only a pool-filter comment) | Research only: trade fee + protocol share, adaptive fees when enabled, tick arrays, transfer fees must be modeled if/when added | N/A |

No adapter is promoted: statuses stay as-is (none `OnchainDifferentialVerified`/`LiveApproved`). The prompt's `OfflineDifferentialVerified` label does not exist as a distinct enum variant here; `ReferenceTested` is the closest honest state and is not conflated with on-chain proof.

## 6. Dynamic network fees (Phase 5)

- **Base:** per-signature × billed count (scanner: 1 signer; composition re-validates via `arb_tx::validate_fee_snapshot`). `SCAN_BASE_FEE_LAMPORTS=5000` is consumed as lamports-per-signature (name is misleading but semantics are per-signature, flagged `base_fee_defaulted` when unset). No congestion dependence — correct.
- **Priority:** sources labeled distinctly (`v1-sample-converted-*`, `helius-priority-fee-api-*`, `rpc-route-writable-fresh`, `*-stale-*`, `flat_fallback`, `scan-fixed-override`); `priority_stale = source.contains("stale")` now consistent (stale-cache sources contain "stale"); stale/empty samples count **incomplete** via `priority_fee_sample_source_is_fresh`. Percentile = nearest-rank (ceil). Cache: per-writable-set, fresh TTL = refresh (10s), stale retained up to `STALE_CACHE_MAX_FACTOR×` for continuity but never counted fresh; single-flight background refresh, per-provider cooldown + token buckets. Config: fallback 25,000 lamports, cap 100,000, CU basis 1,400,000 (requested limit), percentile 9000 bps. **Not changed** (no tuning to manufacture profits).
- **V0/V1:** conversion to V1 total happens once (`v1_total_from_cu_price_samples`); V1 totals are never re-multiplied by CU. `FeeSnapshot.transaction_version` + `validate_against` reject cross-version mismatches.
- **CU:** workspace config supports measured mode (derived from simulated `units_consumed` + safety margin + fixed overhead, default) — scanner estimates use the configured requested limit (correct basis pre-simulation). Part 2 must reprice with simulated CU before any simulation-verdict claim.
- **Jito:** see §1 fix. In shadow, `bundle_enabled=false`, tip=0, source `jito-bundle-disabled`, in every snapshot. Future bundle mode must add `tip_floor`/market-percentile inputs per the fields in the brief; not implemented (correctly gated off).

## 7. ATA inventory & rent (Phase 6)

`arb-tx::ata_inventory` already implements the required model: identity `(owner, mint, token_program)`, `dedupe_requirements`, derived ATA address, rent-exempt via official `Rent::minimum_balance(space)` (165 classic; Token-2022 assumed-space headroom when exact TLV length unknown), setup plans, dust/close policies, accounting metrics. Scanner evaluations emit `ata_rent_deducted_from_route_profit=false` and the classifier never reduces profit for unknown wallet funding. Rent is locked capital / recovered on close — separate from trading PnL (double-entry `AssetAtaRent`). Gap for Part 2: scanner owns no wallet inventory, so execution-readiness funding checks happen in the bot executor only.

## 8. Borrow sizing & marginal filter (Phase 7)

- Bounds in evaluation: `min_loan_amount` (0.001 SOL) ≤ `min(reserve_available, scan_cap)`. Scanner cap comes from `SCAN_MAX_NOTIONAL_*` (**3 SOL** in `.env`) while live risk caps `MAX_NOTIONAL_RAW/LAMPORTS` are **0.1 SOL** — the scanner does **not** read the live caps. Evaluations now report both env caps (`max_notional_raw_env`, `max_notional_lamports_env`) alongside the applied scan cap so Part 2 cannot mistake a >0.1 SOL shadow candidate for executable under current risk config. No cap was raised/lowered by this task.
- Sizing: analytical seed + bounded exact-quote refinement (budget ≤2048, default 2048), boundary candidates; per-evaluation JSON already reports best/min/max, evaluations, infeasible, price-impact rejects, budget-exhausted, `continuous_model_maximum_proven`. Existing differential oracle tests (`borrow_sizing_differential.rs`, exhaustive-vs-optimizer) pass within `arb-strategy` (212 unit + integration suites).
- Marginal filter: `route_marginal_verdict(flash_fee_fraction, margin_bps=0)` / bidirectional 2-hop combination. `Reject` only on a mathematical upper bound including the flash-fee fraction (adding network costs can only lower profit further, so Reject stays sound); `Unknown` (missing depth/fee inputs) fails open to exact quoting — never a blind reject. No false-negative found in existing differential coverage; a dedicated filter-vs-exhaustive property sweep across 2/3/4-hop variable/dynamic-fee cases remains a Part 2 hardening item (stated honestly, not claimed done).

## 9. Snapshot & scanner reliability (Phase 8) — assessment

Coherence: `SnapshotView::coherent(max_slot_skew)` gates quoting; evaluation additionally re-checks pool digests vs discovery view (`ensure_pool_unchanged`) and flash-terms digest parity at build time. Provider layer: per-provider cooldowns + rate tokens distinguish rate-limit from failure paths; Helius priority API is tried before `getRecentPrioritizationFees`. Remaining known issues from prior runs (not re-measured in Part 1; no new scanner run executed): `pool_snapshot_drift` rejections, "all HTTP snapshot providers are cooling down", deferred quotes. Throughput/latency percentiles were **not** measured in Part 1 (offline task) — Part 2 shadow run must emit them; no theoretical targets are claimed here.

## 10. Changes made (Part 1)

Backups (pre-edit copies, per instructions): `artifacts/backups-part1-20261229/pricing.rs`, `…/evaluation.rs`.

| File | Change |
|---|---|
| `apps/bot/src/scanner/scan_multi/pricing.rs` | `jito_bundle_effective()` pure guard + `jito_bundle_enabled_for_scanner()` env wrapper; `external_costs()` uses it instead of raw `JITO_BUNDLE_ENABLED`; unit test `jito_bundle_effective_requires_submission_authorization` (truth table incl. deployed `.env` combination + policy-completeness assertion) |
| `apps/bot/src/scanner/scan_multi/evaluation.rs` | Priority-fee writable set now = route pools ∪ Kamino `required_accounts` ∪ loan mint (deduped); diagnostics emit `priority_fee_writable_account_count`, `max_notional_raw_env`, `max_notional_lamports_env` |
| `docs/reports/PROFIT_VERIFICATION_PART1_2026-12-29.md` | This report |
| `~/.cursor/skills/solana-hft-profit-verification-part1/SKILL.md` | Task skill (machine-local factory protocol) |
| `artifacts/part1-workspace-test.log`, `artifacts/part1-clippy.log` | Raw verification logs (untracked) |

No `.env` changes. No config-value changes. No literal secrets appear in any changed file (fee values are public protocol/config constants).

## 11. Tests executed (exact results)

- `cargo fmt --all` (apply) then `cargo fmt --all -- --check` → **exit 0**
- `cargo test -p bot jito` → 3 passed (incl. new guard test), 0 failed
- `cargo test -p arb-kamino-klend -p arb-strategy` → all suites ok, 0 failed (9 + 22 + 212 + 15 + 1 + 43 …)
- `cargo test -p arb-raydium -p arb-damm-v2 -p arb-meteora-dlmm -p arb-raydium-amm-v4 -p arb-raydium-stable -p arb-meteora-damm-v1 -p arb-meteora-dlmm-pro -p arb-tx` → all suites ok, 0 failed
- `cargo test --workspace` → **exit 0; 1476 passed, 0 failed** (full log: `artifacts/part1-workspace-test.log`)
- `cargo clippy --workspace --all-targets --all-features -- -D warnings` → **exit 0, no warnings** (`artifacts/part1-clippy.log`)

Not run (Part 2): shadow scanner run, CU/simulation probe against a positive candidate, live-config reload test under a production-shaped env (guard unit-tested purely instead; deliberately not flipping live env vars on this machine).

## 12. Remaining risks / unresolved (Part 2 entry criteria)

1. **No proven positive route yet.** Part 2: shadow run from targeted inventory (~106 pools), staged expansion to SOL pairs listed in the brief; emit the §17-schema report per route; only a positive-after-all-costs candidate proceeds to V1 composition + `simulateTransaction` (no signature/broadcast; context slot ≥ quote slot; compare quoted vs simulated outputs and modeled-vs-actual repay — remembering modeled floor fee ≥ actual on-chain fee today).
2. Priority writable set still excludes wallet ATA/token accounts and DEX vault accounts beyond Kamino's required list; coverage count is now reported, but the estimate remains an approximation when the composed set differs (documented, not hidden).
3. Scanner sizing cap (3 SOL) vs live risk cap (0.1 SOL) divergence — decide before Part 2 whether shadow discovery should stay wide (reporting-only) with executability filtered at composition.
4. DAMM v2 referral-share labeling; DLMM/DAMM-v2/Raydium CPMM+CLMM remain `Unverified` by gate (differential-on-chain proof pending — Part 2 simulation of a candidate is the first such proof opportunity, per-adapter).
5. Marginal-filter dedicated false-negative sweep (variable/dynamic fees, 2–4 hops, both directions) and cache-age/slot fields in `FeeSnapshot` (currently source+flags+timestamp only) — reporting hardening.
6. Fourth Kamino reserve from the prior transcript needs a correct pubkey transcription before inclusion.
7. `cu_probe.rs` still calls `external_costs` with pool-only writable accounts (probe tool, not the production scanner path) — align if the probe is used for decisions.

## 13. Final status

**`READY_FOR_SHADOW`** — Part 1 complete: accounting verified against official sources and live Kamino data, two scanner fee-path defects fixed with tests, workspace/clippy/fmt green. Not `READY_FOR_SIMULATION`: no positive candidate has been proven in a Part 2 shadow run yet, and simulation must wait for one. `READY_FOR_LIVE_EXECUTION` is not used, per instructions.
