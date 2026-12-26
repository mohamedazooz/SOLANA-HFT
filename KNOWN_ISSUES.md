# Known Issues — Fresh Audit (this session)

Each finding: ID, severity, file/line, evidence, status. Baseline `1c11b813`.
Earlier-session findings (fixed at prior baselines) are kept at the bottom for
history; their baselines are noted inline.

## Engines review 2026-12-24 (vs solana-info plan of record)

Full matrix: `docs/audit/ENGINES-REVIEW-2026-12-24.md`. Shadow-only pass;
no signing/submission code paths enabled; mainnet-live remains hard-blocked.

### O-002 · S3 · `FeeLedger` totals used unchecked `sum()` — **RESOLVED**
- **Where:** `crates/arb-types/src/lib.rs::FeeLedger::{total_for,total_lamports}`.
- **Evidence:** Plain `Iterator::sum()` over `u128` wraps on overflow in
  release builds, so a corrupt/hostile ledger could total to a small
  "cheap" value downstream. Same shape as the solana-info ledger audit fix.
- **Fix:** Saturating accumulation (`u128::MAX` clamp, fail-visible).
- **Test:** `fee_ledger_totals_saturate_instead_of_wrapping` (arb-types, passes).

### L-005 · DW-B fee-decay has no live trigger evidence (carried)
- **Where:** `crates/arb-strategy/src/fee_decay.rs` (new this pass).
- **Evidence:** Scheduling model is unit-proven (3-regime decay, watchlist
  eviction/pop) against KB `04-dynamic-fees.md`; solana-info's bounded live
  runs found zero profitable routes, so no decay trigger has fired live in
  either repo. Projections remain scheduling heuristics only — the
  authoritative fee is always a fresh adapter requote at trigger time.

### Verified-in-this-pass (no code change; analogues absent in HFT)
- Flash fee subtracted exactly once at plan level — regression test
  `flash_fee_is_subtracted_exactly_once_in_plan_net` (arb-strategy).
- `borrow_index` via `u8::try_from` in both arb-tx composers (no truncation).
- Kamino `lending_market_authority` derived directly; no silent fallback.
- V1 priority fee from landed totals (`arb-executor/src/v1_priority.rs`);
  CU limit is never an input.
- Scanner FIFO caches + funnel counts: regression tests pass
  (`cargo test -p bot evict` 3 passed; `funnel` 1 passed). Live-evidence
  gates in `docs/SCANNER_RELIABILITY_TODO.md` remain OPEN by design.

## Fixed 2026-12-22 (all-adapters/canary execution, gate G1)

### O-001 · S1 · `sendTransaction` blind-retried after ambiguous failure — **FIXED**
- **Where:** `crates/arb-provider/src/rpc_transport.rs::call_with_failover`,
  `apps/bot/src/transports.rs::send_signed_wire` (fallback removed),
  `apps/bot/src/bootstrap.rs` (dead `rpc_url` field removed).
- **Evidence:** A failed `call_with_failover("sendTransaction", …)` was
  followed by `.or_else(|_| transport.call_url(rpc_url, "sendTransaction", …))`,
  and `call_with_failover` itself advanced to the next endpoint after any
  network attempt. On an ambiguous outcome (timeout/close after the bytes
  reached the wire) the same signed transaction could be dispatched twice.
- **Fix:** `sendTransaction` is single-attempt in the pooled transport:
  once a network attempt is made, its outcome is final. Endpoint
  *selection* failures before any byte is sent (cooldown, quota,
  unsupported method) still advance to the next healthy endpoint. The bot
  submitter no longer has a `call_url` fallback; ambiguous failures surface
  to the caller, which reconciles the pre-dispatch durable journal entry
  by signature instead of resubmitting.
- **Tests:**
  `send_transaction_never_blind_retries_after_ambiguous_failure`
  (`crates/arb-provider/tests/transport.rs` — second endpoint receives
  zero requests) and
  `send_transaction_is_single_attempt_and_never_blind_retries_on_failover`
  (`apps/bot/src/transports.rs` — replaces the former failover-expecting
  test; also pins `maxRetries=0` on skip-preflight). Both pass;
  `cargo test --workspace --locked --offline` green (1008 passed) at the
  pre-fix baseline of this branch.

## Fixed in this session (baseline `c9cddf7`, 2026-12-20, Phase A)

### F-005 · S1 · failover last-resort pass retried endpoints in active cooldown
- **Where:** `crates/arb-provider/src/rpc_transport.rs::call_with_failover`
- **Evidence:** When every endpoint was in cooldown, the previous
  last-resort loop retried each of them once — including endpoints cooling
  down from HTTP 429 — amplifying rate limiting and violating the directed
  requirement that a provider in active cooldown is never retried.
- **Fix:** Removed the last-resort pass. Every failover attempt now applies
  hard gates in order: endpoint cooldown, documented method support, atomic
  quota reservation. When all endpoints are unavailable the call fails
  closed with the typed cooldown error.
- **Test:** `cooldown_is_enforced_in_all_failover_paths`
  (`crates/arb-provider/tests/transport.rs`) — a single 429 endpoint receives
  exactly one HTTP request; immediate retries fail with typed `RateLimited`
  and zero network I/O.

### F-006 · S2 · 429 classification by string matching; Retry-After ignored
- **Where:** `crates/arb-provider/src/rpc_transport.rs`,
  `apps/bot/src/rpc.rs` (3 sites), `crates/arb-provider/src/lib.rs`
- **Evidence:** 429 detection used `err.to_string().contains("429")`;
  `Retry-After` response headers were never parsed, so cooldowns could not
  honor the provider's requested wait.
- **Fix:** `ProviderError::RateLimited { retry_after_ms }` typed variant;
  the agent uses `http_status_as_error(false)` and parses `Retry-After`
  delta-seconds structurally; `ArbError::is_rate_limited()` replaces string
  matching at the migrated call sites. See ADR 0007.
- **Tests:** `retry_after_header_is_typed_and_extends_cooldown`,
  `call_url_returns_typed_rate_limit`,
  `rpc_transport::tests::retry_after_parses_delta_seconds_only`.

### F-007 · S1 · no proactive quota manager (weighted rotation is not one)
- **Where:** provider layer (`crates/arb-provider`, scanner `providers.rs`)
- **Evidence:** No token buckets, no per-method accounting, no atomic
  reservation/refund, no monthly quota tracking; unknown quota could be
  treated as unlimited.
- **Fix:** `arb_provider::quota::QuotaManager` — integer milli-token buckets
  per provider+method, atomic reservation with refund-on-drop unless
  committed, conservative consumption on ambiguous outcomes, documented
  rates with a 20% safety margin, per-method overrides and `"*"` wildcards,
  conservative assumption policy (effective 1 req/s) for unknown hosts, and
  bounded-jitter exponential backoff. Typed capability registry in
  `arb_provider::capabilities` replaces the duplicated scanner quota table.
  Bot `build_pooled_transport` uses `new_quota_managed`.
- **Tests:** 13 quota unit tests (capacity/refill, no oversubscription under
  32-thread concurrency, per-method isolation, unknown-quota assumption,
  cooldown/Retry-After, backoff bounds) and 3 transport integration tests
  (`quota_manager_blocks_requests_before_network_io`,
  `ambiguous_timeout_keeps_quota_consumed`, plus the registry tests).

## Fixed in this session (baseline `31772e3`, 2026-12-20)

### F-004 · S1 · Meteora venue-API pagination silently dropped the terminal page's pools
- **Where:** `apps/bot/src/universe.rs::fetch_meteora_pages` (helper
  `process_meteora_page`); secondary: `classify_dex` program-id fallback.
- **Evidence:** The terminal-page condition (`rows.is_empty() ||
  body["hasNextPage"] == Some(false) || rows.len() < page_size`) executed
  `break` BEFORE the page's rows were parsed and pushed into the inventory.
  Every pool on the final page of the Meteora DLMM and DAMM v2 inventory APIs
  was silently dropped from the generated inventory file. A single-page result
  set (≤ `page_size` pools) lost all of its pools. Because
  `bootstrap.rs` → `loops_from_inventory_file` / `parse_inventory` /
  `select_route_universe` only ever see the written file, those pools were
  absent from two-leg loop generation and the multi-hop route universe — no
  two-pool DLMM loop could be built over them. The Raydium paginator
  (`fetch_raydium_pages`) parses rows before its terminal check and was not
  affected; the two implementations had drifted apart.
- **Fix:** Extracted `process_meteora_page`, which parses the page's rows
  first and only then evaluates the terminal condition (empty page,
  `hasNextPage=false`, or short page); `fetch_meteora_pages` delegates to it,
  matching the Raydium ordering. Also fixed `classify_dex` to recognize the
  DLMM program id (`MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID`) in its
  `program_id` fallback chain — previously only Raydium/DAMM ids were
  recognized and the trailing `hint == "Meteora-DLMM"` branch was dead code —
  and removed a duplicated doc-comment line on `two_leg_loops`.
- **Tests:** 9 new regression tests in `apps/bot/src/universe.rs`:
  `meteora_terminal_page_rows_are_kept`, `meteora_short_page_rows_are_kept`,
  `meteora_full_page_with_next_is_not_terminal`,
  `meteora_empty_page_is_terminal_without_rows`,
  `meteora_pagination_keeps_rows_from_every_page_including_the_last`,
  `meteora_page_without_data_array_is_an_error`,
  `classify_dex_falls_back_to_the_dlmm_program_id`,
  `classify_dex_rejects_an_unknown_program_id`,
  `classify_dex_prefers_an_explicit_dex_hint`.
  Workspace: 885 passed / 0 failed (baseline 867 / 0; +9 tests × the two bot
  test binaries that include `universe.rs`).

## Fixed in this session

### F-002 · S2 · multi-hop (N>2) borrow-index instruction ordering was untested
- **Where:** `crates/arb-tx/tests/compose.rs` (test-only gap over
  `crates/arb-tx/src/lib.rs::compose_multi_hop_flash_arb`)
- **Evidence:** The 2-hop composer had `tip_shifts_borrow_index_to_one`, but the
  multi-hop composer was only exercised with `tip = None`, so the mandated
  regression ("borrow index computed from the final assembled vector, for each
  supported instruction ordering") had no coverage on the N-hop path. A wrong
  borrow index there would make the on-chain kLend flash-repay check fail
  (`programs/klend/src/lending_market/flash_ixs.rs` loads the instruction at
  that index from the instruction sysvar and requires it to be the matching
  flash borrow), failing the whole atomic transaction.
- **Fix:** Extracted the 3-hop real-adapter fixture into
  `build_three_hop_fixture()` (shared by both tests) and added
  `multi_hop_tip_precedes_borrow_and_repay_encodes_that_index`, which composes
  a 3-hop plan with a leading `MIN_BUNDLE_TIP_LAMPORTS` tip transfer and
  asserts: `borrow_index == 1`, instruction[0] is the tip transfer, the flash
  borrow sits at `borrow_index`, and the flash-repay instruction data encodes
  that exact index (klend-interface wire layout: discriminator(8) ||
  liquidity_amount(u64 LE) || borrow_instruction_index(u8)), plus V1 seal+sign.
- **Test:** both 3-hop compose tests pass; workspace 627 passed / 0 failed.

### F-003 · S3 · panic path when the optional Yellowstone gRPC worker thread cannot spawn
- **Where:** `apps/bot/src/yellowstone_grpc.rs::spawn_grpc_worker`
- **Evidence:** `.expect("spawn yellowstone grpc worker")` on
  `std::thread::Builder::spawn`. A thread-spawn failure (resource exhaustion at
  startup) aborted the bot instead of degrading to the supported WebSocket-only
  ingestion path, which the module's own invariant documents as the production
  account source.
- **Fix:** Match on the spawn result; on failure, `warn!` and return `None`
  (worker disabled), matching the existing invalid-config handling in the same
  function.
- **Test:** no automated test (OS thread-spawn failure is not injectable in
  unit tests without platform-specific fault injection); verified by
  `cargo check -p bot --features geyser` and the workspace suite.

## Verified in this session (against pinned sources; no action)

### V-007 · Kamino flash-loan fee parity re-verified against pinned on-chain source
- **Where:** `crates/arb-kamino-klend/src/lib.rs::calculate_origination_fee`
  vs `klend @ 686913e` `programs/klend/src/state/reserve.rs::calculate_fees`
  and `programs/klend/src/utils/fraction.rs::to_round`.
- **Evidence:** On-chain Exclusive path is `amount.mul(Fraction::from_bits(fee_sf))`,
  floored at a minimum fee of `1`, `>= amount` → `BorrowTooSmall`, then
  `to_round()` = `self.round().to_num()` on the same `fixed` U68F60 type
  (round-half-away-from-zero). The adapter performs exactly this sequence with
  `Fraction::from_bits(u128::from(fee_sf))`, `max(Fraction::ONE)`, the same
  `BorrowTooSmall` guard, and `fee_f.round().to_num::<u64>()`. No-referrer path
  (`referral_fee = 0`) matches `None` referrer accounts in both instructions.
  Bit-identical; the A7 parity tests remain valid.

### V-008 · Devnet transaction evidence — **RESOLVED 2026-12-22: independently verified on-chain**
- **Resolution (2026-12-22, this execution stream):** fetched both
  transactions directly from `https://api.devnet.solana.com`
  (`getTransaction(yyjsonParsed, finalized)`) from the operator machine
  (the earlier downgrade was a sandbox-network limitation, now lifted):
  - ATA-creation tx `bzjJs2C8FZaMFnzShdFyG7MgUengDY7cjHvtymvUQFsnZFPwYqPf3YWJFVt6RfAxGncifnxTx3KfmsD9TAvz2Vm`:
    slot 530093146, `err: None`, fee 5,000, CU 32,830; created the wallet's
    WSOL ATA (`ApBJxqmr…`) and intermediate ATA (`FKSo4mSL…`, mint
    `96mmVbdM…`).
  - Arb tx `7Xj8vPGnBxoDw4DJaT1qqqhRFTs1r9wwDozs49ifmpJXpNHNBFP7CvzXa41ttpwhrmGg7wdajCyuNA`:
    slot 530093245, `err: None`, fee **705,000** (5,000 signature + 700,000
    priority), CU **127,260**; top-level instructions
    `[KLend borrow, DLMM swap, DLMM swap, KLend repay]`; wallet WSOL ATA
    token delta **+3,663,935**; wallet lamport delta −705,000 (fee only).
    Net realized profit recomputes independently to
    +3,663,935 − 705,000 = **+2,958,935 lamports**, exactly as reported.
  - Evidence class upgraded: `HYPOTHESIS` → `VERIFIED_ON_CHAIN` for the
    2026-12-06 execution. A fresh proof on the current branch is still
    required before Canary (code has moved since), but the pipeline's
    Devnet executability is no longer in doubt.
- **Where:** `docs/reports/DEVNET-EXECUTION-REPORT-2026-12-06.md` (claims
  finalized tx `bzjJs2C8…z2Vm` with reconciled +2,958,935 lamports PnL).
- **Evidence:** Verification attempts from this sandbox: direct Devnet RPC
  (`api.devnet.solana.com` `getTransaction`) blocked (no outbound HTTP from the
  sandbox shell); Solscan HTML page is JS-rendered (no tx data in static
  content); Solscan public API endpoints returned 404 / unreachable. The
  signature therefore remains **unverified third-party self-reported evidence**
  (class: `HYPOTHESIS` in the knowledge-base evidence taxonomy). It must not be
  cited as `VERIFIED_ON_CHAIN` until someone with RPC access fetches the
  finalized transaction, its metadata, pre/post token balances, fee data and
  independently recomputes the PnL. This conflicts with treating the Devnet
  report as settled proof (as `KNOWN_ISSUES.md` V-004 and the old baseline did)
  and supports PR #65's stricter stance; PR #65's claim that Devnet proof is
  *entirely blocked* is itself stronger than the evidence (the pipeline,
  simulation and composition proof chain is real; only the on-chain
  transaction's provenance is unverified).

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

## Open findings (this session, not fixed here)

### O-001 · S1 · `sendTransaction` retried after ambiguous failure — **RESOLVED 2026-12-22**
- See the 2026-12-22 fixed entry at the top of this file: single-attempt
  policy in `call_with_failover`, fallback removed from
  `send_signed_wire`, regression tests on both layers.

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
- **L-004 ? Windows OpenSSL ? RESOLVED in `feat/analytical-dynamic-loan-sizing`:**
  patched the pinned `solana-secp256r1-program` 2.2.4 host verifier to use
  RustCrypto `p256` instead of OpenSSL, added the vendored package to the
  workspace, and removed obsolete Windows OpenSSL dev-dependencies/features.
  `cargo tree --offline -e all -i openssl-sys -p arb-strategy` confirms that
  `openssl-sys` is absent; the replacement verifier tests pass 4/4.

## Deletion registry

No code was deleted in this session; nothing to register. The freshest
candidate for future dead-code review remains `docs/` archive material
(`docs/archive/`), which is documentation, not compiled code.

## Earlier sessions (history, baseline `9dc6ceb` unless noted)

### F-001 · S3 · garbled multi-line error string in Jito policy rejection — FIXED (prior session)
- **Where:** `apps/bot/src/scanner/scan_multi/pricing.rs` (`resolve_jito_tip_policy`)
- **Evidence:** The rejection message for `SCAN_JITO_TIP_LAMPORTS` set while
  `JITO_BUNDLE_ENABLED=false` contained ~17 interior spaces from an earlier
  manual line-wrap. Cosmetic/observability only; rejection logic was correct.
- **Fix:** Rewrapped as a proper Rust continued string literal.
- **Test:** `jito_tip_policy_matches_bundle_execution_configuration` covers the
  rejection path.
