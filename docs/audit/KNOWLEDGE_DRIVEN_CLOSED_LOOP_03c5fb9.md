# Knowledge-driven closed loop — current origin/main

**Date:** 2026-12-20  
**Pass:** discover → fix → re-verify → close or block.  
**Tree changed:** detached worktree `C:\Users\azoozz\Projects\SOLANA-HFT\.worktree-closed-loop-03c5fb9` at `03c5fb94cd74e3abd3eda443920eb7e8657eba98`.  
**Not in this pass:** live submit, production keys, mainnet canary enablement, commit, PR.

This file does not overwrite `docs/audit/KNOWLEDGE_DRIVEN_LATEST_MAIN.md` or `docs/audit/KNOWLEDGE_DRIVEN_STEP0_STEP1.md`. Those earlier reports remain the read-only baseline.

## 1. SHAs re-measured this pass

| Item | Command | Observed |
| --- | --- | --- |
| Local dirty HEAD | `git rev-parse HEAD` in `C:\Users\azoozz\Projects\SOLANA-HFT` | `ac23ca362c6c91a155d081fe79569877e780b474` |
| `origin/main` after `git fetch origin` | `git rev-parse origin/main` | `03c5fb94cd74e3abd3eda443920eb7e8657eba98` (`docs: add solana-info driven HFT implementation plan (#112)`, 2026-12-20 10:33:18 +0200) |
| Local vs origin | `git status -sb` | `main...origin/main [behind 5]` |
| Implementation worktree | `git worktree add --detach ... 03c5fb94...` | HEAD `03c5fb94cd74e3abd3eda443920eb7e8657eba98` |
| solana-info | `git rev-parse HEAD` in `C:\Users\azoozz\Projects\solana-info` | `9226d41e98b15421129184dc7956f48fd50c42dd` |
| DLMM commons pin | `crates/arb-meteora-dlmm/Cargo.toml` | `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1` |
| Kamino klend-interface pin | workspace `Cargo.toml` | `c3258aaab68c1820fb0e34cab33d0d5e09ebf118` |

Dirty local files were not reset, stashed, checked out, or cleaned. Implementation stayed in the clean worktree so dirty adapter edits could not contaminate the baseline.

## 2. Closed-loop findings

Each row is: finding → fix → test evidence → status.

### P1.1 Canary runbook vs `Config::default`

- **Reproduce:** `docs/runbooks/canary-mainnet.md:3-6` claimed `AppMode::Production` and `enable_live_submit=true`. `crates/arb-config/src/lib.rs:697-709` defaults to `AppMode::Shadow`, `SignerBackend::Disabled`, `enable_live_submit=false`. Same stale sentence in `IMPLEMENTATION_GAP_ANALYSIS.md:28` and `docs/architecture/CRATE_AND_MODULE_LAYOUT.md:76`.
- **Fix:** Rewrote those three docs to the fail-closed code. Did not enable live submit.
- **Evidence:** `cargo test -p arb-config --locked --offline` → 43 lib + 2 pins passed, including `defaults_are_shadow_without_live_submission`.
- **Status:** **closed**

### P1.2 DAMM v2 upstream commit pin

- **Reproduce:** `crates/arb-damm-v2/Cargo.toml` has no git rev. Comments named `MeteoraAg/damm-v2` `programs/cp-amm/src` without a SHA.
- **Evidence gathered:** Fetched `https://github.com/MeteoraAg/damm-v2`. Local `POOL_ACCOUNT_LEN` 1112 / `Pool::INIT_SPACE` 1104 matches both `5398b5c7c534de014091132da37c6478cce671a8` (release 0.2.5, 2026-10-15) and `ebaab5e3f2170e3a7e2ece2796b42e4acd2409ce` (main after 0.2.6 merge, 2026-12-17). RateLimiter does **not** match either revision: 0.2.5 `fee_rate_limiter.rs` applies a volume limiter; 0.2.6 charges `cliff_fee_numerator`; this adapter rejects the mode (`fees.rs:273-278`, test `rate_limiter_pool_is_rejected`).
- **Fix:** Recorded the blocker in crate comments, `Cargo.toml` description, and `docs/research/source-register.md`. Did **not** invent a pin. Did **not** rewrite DAMM math.
- **Status:** **blocked** — unique matching revision cannot be proven.

### P1.3 Raydium `transfer_fee` maps `get_extension` error to `Ok(0)`

- **Reproduce:** On `03c5fb9`, `crates/arb-raydium/src/lib.rs:316-321` returned `Ok(0)` for any `get_extension::<TransferFeeConfig>()` error, including a present but corrupt TLV.
- **Fix:** `transfer_fee` now unpacks, reads TLV types, returns `0` only when `TransferFeeConfig` is absent, and rejects a present undecodable config (`lib.rs:311-343`).
- **Evidence:** `transfer_fee_is_zero_only_when_transfer_fee_config_is_absent`, `transfer_fee_rejects_present_but_undecodable_transfer_fee_config`. `cargo test -p arb-raydium --locked --offline` → 82 passed.
- **Status:** **closed**

### P1.4 DLMM `DefaultAccountState` decode failure ignored

- **Reproduce:** `mint_account_from_snapshot` used `if let Ok(state)` (`lib.rs:584-592` on `03c5fb9`). Corrupt extension bytes skipped the frozen-state reject.
- **Fix:** Decode failure is now `DecodeError::Malformed` (`lib.rs:584-599`). Frozen still rejects.
- **Evidence:** `frozen_default_account_state_mint_is_rejected`, `undecodable_default_account_state_mint_is_rejected`. `cargo test -p arb-meteora-dlmm --locked --offline` → 11 lib + 49 fixtures + 1 live_slot + 1 sdk_historical = 62 passed.
- **Status:** **closed**

### P1.5 DLMM `end_bin` stays `None`

- **Reproduce:** Quote return set `end_bin: None`. Commons `quote_exact_in` (`commons/src/quote.rs:543-649` at pin `1532e54`) copies `LbPair` and `SwapExactInQuote` has only `amount_out`, `fee`, `protocol_fee`.
- **Fix:** Left `None`. Documented why in the adapter comment (`lib.rs:2076-2081`), gap analysis, and `OPEN_QUESTIONS.md` #11. Fixture asserts `quote.end_bin == None`. Did not copy the depth-walk landing bin.
- **Status:** **closed as documented None** (commons does not provide the field)

### P1.6 Unknown fee vs zero

- **Reproduce:** `ProtocolQuote` fee fields remain `u64`. Raydium `transfer_fee` could emit `0` for unknown extension state. Kamino `flash_loan_terms` used `if let Ok(config)` on `TransferFeeConfig`. DAMM `fees_on_input` mapped an unknown collect-fee mode to `false`.
- **Fix:** Smallest compatible fail-closed design: keep `u64`, document that zero means known zero, and reject unknown state before a quote is emitted. Raydium and Kamino transfer-fee paths now reject undecodable configs. DAMM unknown `collect_fee_mode` rejects (`lib.rs:475-486`). Known-absent creator fees stay `0`: DAMM `PoolFeesStruct` has no creator-fee bucket; DLMM commons quote has no creator fee; CLMM pool at `6d7a0f82` stores `pool_creator` and protocol/fund buckets, not a CPMM-style creator-fee rate.
- **Evidence:** Raydium/Kamino/DAMM tests above; `cargo test -p arb-protocol-interface --locked --offline` → 8 passed.
- **Status:** **closed** for adapter fail-open zeros. Shared `u64` still cannot *represent* unknown; that representation gap is accepted under the “smallest compatible fail-closed design” instruction.

## 3. Remaining protocol loop

### DAMM v2 unsupported modes

- RateLimiter remains rejected (`marginal_rate.rs` `rate_limiter_pool_is_rejected` passed).
- Unknown collect-fee / activation / fee-version values already rejected at decode (`state.rs` `rejects_unknown_enums_and_versions`).
- `fees_on_input` no longer fail-opens an unknown mode.
- Math was not rewritten.

### Raydium CPMM/CLMM

- Transfer-fee fail-open closed (P1.3).
- `decode_mint` already fail-closed `DefaultAccountState` decode.
- README min-out prose updated to match builders that keep net receipt units (`cpmm.rs:1039-1045`, `clmm.rs:1394-1400`).
- Comment pins `3d691227` / `6d7a0f82` remain comments, not Cargo git deps. Not changed this pass.

### Kamino

- Flash fee path still matches pinned `klend-interface` exclusive no-referrer math (`golden_flash_fee_matches_klend_exclusive_path_without_referrer` passed).
- Instruction builder still calls pinned `flash_borrow_reserve_liquidity` / `flash_repay_reserve_liquidity`.
- Transfer-fee decode fail-open closed; test `kamino_undecodable_token_2022_transfer_fee_config_fails_closed` passed.
- `cargo test -p arb-kamino-klend --locked --offline` → 10 lib + 17 fixtures passed.
- `DEFAULT_MINIMUM_FLASH_LOAN_FEE_SF` remains a local modeling floor, not an on-chain pin mismatch.

### DLMM remaining accounts

- Existing fixture `instruction_building_spl_pool_uses_legacy_swap` already asserts the built instruction appends `quote.traversed_aux_accounts`.
- Equality between that adapter depth walk and the arrays `commons::quote_exact_in` consumed is **not proven**. Recorded as `OPEN_QUESTIONS.md` #12. On-chain parity is not claimed.

## 4. Commands and results

All commands ran in the worktree after `git rev-parse HEAD` = `03c5fb94cd74e3abd3eda443920eb7e8657eba98`.

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | exit 0 |
| `cargo test -p arb-raydium --locked --offline` | 82 passed |
| `cargo test -p arb-meteora-dlmm --locked --offline` | 62 passed |
| `cargo test -p arb-damm-v2 --locked --offline` | 51 lib + 15 fixtures + 9 marginal_rate = 75 passed |
| `cargo test -p arb-kamino-klend --locked --offline` | 10 lib + 17 fixtures = 27 passed |
| `cargo test -p arb-protocol-interface --locked --offline` | 8 passed |
| `cargo test -p arb-config --locked --offline` | 43 lib + 2 pins = 45 passed |
| `cargo test --workspace --locked --offline` | exit 0; every reported `test result` was `ok` |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | exit 0 |

Dirty-tree tests were not used as evidence.

## 5. Files changed in the worktree

- `crates/arb-damm-v2/Cargo.toml`
- `crates/arb-damm-v2/src/fees.rs`
- `crates/arb-damm-v2/src/lib.rs`
- `crates/arb-damm-v2/src/state.rs`
- `crates/arb-kamino-klend/src/lib.rs`
- `crates/arb-kamino-klend/tests/fixtures.rs`
- `crates/arb-meteora-dlmm/src/lib.rs`
- `crates/arb-meteora-dlmm/tests/fixtures.rs`
- `crates/arb-protocol-interface/src/lib.rs`
- `crates/arb-raydium/src/clmm.rs`
- `crates/arb-raydium/src/lib.rs`
- `docs/18-solana-info-knowledge-implementation-plan.md`
- `docs/architecture/CRATE_AND_MODULE_LAYOUT.md`
- `docs/knowledge/protocols/meteora-dlmm/05-token-2022.md`
- `docs/knowledge/protocols/meteora-dlmm/IMPLEMENTATION_GAP_ANALYSIS.md`
- `docs/knowledge/protocols/meteora-dlmm/OPEN_QUESTIONS.md`
- `docs/knowledge/protocols/raydium/README.md`
- `docs/research/source-register.md`
- `docs/runbooks/canary-mainnet.md`
- `docs/audit/KNOWLEDGE_DRIVEN_CLOSED_LOOP_03c5fb9.md` (this report)

## 6. Remaining open items after the first closed loop

- DAMM v2 unique upstream pin: **blocked**.
- DLMM `end_bin`: remains `None` until commons exposes the ending bin.
- DLMM remaining-account equality vs commons walk / on-chain swap: unverified.
- DLMM on-chain bytecode vs commons `1532e54`: still unverified.
- `ProtocolQuote` fee fields remain `u64`; unknown is rejected at adapters rather than represented as a sentinel.
- Raydium source pins remain comments.
- `QuoteProvenance.provider` still `"snapshot-view"`; account digests still FNV-1a 64.
- Orca/Pump remain fail-closed stubs.
- Dirty local `main` is still behind origin and still dirty; this pass did not merge or commit.

## 7. Risks after the first closed loop

- DAMM quotes remain a local port without a proven unique upstream SHA. Layout match is not math match.
- RateLimiter DAMM pools stay unquoted. That is fail-closed relative to both 0.2.5 and 0.2.6, and it can skip otherwise tradable pools.
- DLMM remaining accounts can still drift from the commons walk if the depth hint under-counts arrays. Admission still uses `quote_exact_in`.
- No live submit, no `.env` read, no production key use.

## 8. Follow-up pass — close remaining executable gaps

User asked to fix the remaining gaps. Same worktree, same SHAs.

### DLMM remaining accounts — closed at quote/SDK level

- **Reproduce:** `quote_exact_in` filled `traversed_aux_accounts` from the adapter depth-hint walk, not from commons.
- **Fix:** After a successful commons quote, remaining accounts are the minimal prefix of `commons::get_bin_array_pubkeys_for_swap` that still lets `commons::quote_exact_in` succeed (`lib.rs:837-884`, `:2031-2044`).
- **Evidence:** `depth_walk_and_quote_cross_bin_array_boundary_downward_into_negative_array` now asserts the two array PDAs. Limit-order tests still require `[array 0]` at size 80 and both arrays at size 150. `cargo test -p arb-meteora-dlmm --locked --offline` → 62 passed.
- **Status:** **closed** for commons quote/account parity. On-chain simulation remains open.

### Raydium comment pins — closed as full SHAs

- Resolved `3d691227` → `3d69122790e97cd6aff24e8ba95940793773f58c` and `6d7a0f82` → `6d7a0f82d2f293c553c69aaf943377367c6c4cc6`.
- Updated adapter comments and `docs/knowledge/protocols/raydium/README.md`. Still comment pins, not Cargo git dependencies, because the crate is a local port.

### DAMM v2 pin — still blocked

- `concentrated_liquidity.rs` exact-in formulas are the same at 0.2.5 and 0.2.6. RateLimiter still matches neither. No SHA recorded as the pin.

### Still blocked / out of scope

- DLMM `end_bin`: commons still returns no ending bin. Left `None`.
- DLMM BPF / `simulateTransaction`: `run_commons_swap_integration.ps1` was not run this follow-up.
- Provenance provider string, FNV digests, Orca/Pump quoting: unchanged.

### Follow-up commands

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | exit 0 |
| `cargo test -p arb-meteora-dlmm --locked --offline` | 62 passed |
| `cargo test -p arb-raydium --locked --offline` | 82 passed |
| `cargo test --workspace --locked --offline` | exit 0 |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | first run failed `clone_on_copy` at `lib.rs:870`; fixed to `*array`; rerun exit 0 |

### Follow-up files

- `crates/arb-meteora-dlmm/src/lib.rs`
- `crates/arb-meteora-dlmm/tests/fixtures.rs`
- `crates/arb-raydium/src/{lib,cpmm,clmm}.rs`
- `crates/arb-raydium/src/clmm_math/{mod,swap}.rs`
- `docs/knowledge/protocols/meteora-dlmm/{OPEN_QUESTIONS,CALCULATION_METHOD_AUDIT}.md`
- `docs/knowledge/protocols/raydium/README.md`
- `docs/research/source-register.md`
