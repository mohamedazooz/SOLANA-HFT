# Knowledge-driven audit — Step 0 baseline + Step 1 quote/fee/provenance contract

**Date:** 2026-12-20  
**Pass:** read-only inspection of the locked committed baseline, plus targeted tests on a detached worktree of that SHA.  
**Not in this pass:** DLMM/DAMM/Raydium/Kamino math rewrites, strategy changes, tx/settlement, live submit, signer, mainnet.

This file is a new audit artifact. It does not edit `docs/audit/MAIN_KNOWLEDGE_GAP_REPORT.md` or any other dirty user file.

## 1. Locked scope used

- First deliverable: Step 0 inventory + source-pin matrix, then Step 1 shared quote/fee/provenance contract.
- Authority for SOLANA-HFT code: locked SHA `9e7238b6e52691cbc787876800f4fae7530fa2b0`.
- Authority for protocol knowledge: `C:\Users\azoozz\Projects\solana-info` at `9226d41e98b15421129184dc7956f48fd50c42dd`. Secondary: SOLANA-HFT `docs/knowledge`. Untracked `main-knowledge/` is **not** authority.
- Gaps are reported. Adapters were not rewritten.
- Dirty working tree was preserved. No `git reset` / `checkout` / `stash` / `clean`.
- No live submit, no `.env` secret reads.

## 2. SHAs verified

| Item | Command | Observed |
| --- | --- | --- |
| SOLANA-HFT local HEAD | `git rev-parse HEAD` | `ac23ca362c6c91a155d081fe79569877e780b474` |
| Locked audit authority | named in prompt; `git rev-parse` at start of pass | `9e7238b6e52691cbc787876800f4fae7530fa2b0` |
| `origin/main` at start of pass | `git rev-parse origin/main` | `9e7238b6e52691cbc787876800f4fae7530fa2b0` |
| Local vs origin at start | `git status -sb` | `main...origin/main [behind 3]` |
| Dirty porcelain count at start | `git status --porcelain` | 81 lines |
| solana-info HEAD | `git rev-parse HEAD` in solana-info | `9226d41e98b15421129184dc7956f48fd50c42dd` |
| `origin/main` at end of pass | `git rev-parse origin/main` | **`03c5fb94cd74e3abd3eda443920eb7e8657eba98`** (moved during this audit) |

**Material fact:** `origin/main` moved after the lock. Commits after `9e7238b`:

- `7c454d9` Integrate scanner hydration, analytical sizing and protocol audits (#111)
- `03c5fb9` docs: add solana-info driven HFT implementation plan (#112)

All Step 0/1 code findings below are from `git show 9e7238b:…` or a detached worktree of that SHA. Later `origin/main` is **not** baseline. Dirty-tree extras are labeled separately.

Local HEAD remains `ac23ca3`. After the remote move, local `main` is behind more than 3 commits. The dirty tree was not updated.

## 3. Step 0 — baseline inventory

### 3.1 Workspace crates on locked SHA `9e7238b`

From `git show 9e7238b:Cargo.toml` members:

`arb-types`, `arb-errors`, `arb-math`, `arb-config`, `arb-provider`, `arb-ingestion`, `arb-state`, `arb-protocol-interface`, `arb-meteora-dlmm`, `arb-damm-v2`, `arb-raydium`, `arb-kamino-klend`, `arb-strategy`, `arb-tx`, `arb-executor`, `apps/bot`, `vendor/solana-secp256r1-program`.

`git ls-tree -d 9e7238b crates/` matches that list. **No** `arb-orca-whirlpool`, **no** `arb-pump`.

`arb-math` on `9e7238b` has `src/lib.rs` only. **No** `src/wide.rs`.

`arb-strategy/src` on `9e7238b`: `analytical.rs`, `bamos.rs`, `costs.rs`, `evaluation.rs`, `graph.rs`, `lib.rs`, `optimizer.rs`, `risk.rs`, `single_bin.rs`, `slot_cadence.rs`, `tx_limits.rs`. **No** `segments.rs`.

Locked SHA **does** contain a vendored `Solana-DeFi-Knowledge/` tree. It does **not** contain `HFT-FUNCTION-CATALOG.md`. That catalog lives in solana-info and is the function-table authority for this pass.

### 3.2 Dirty-tree extras — NOT baseline

Uncommitted / untracked on the working tree (preserved, not audited as baseline):

| Path | Status vs `9e7238b` |
| --- | --- |
| `crates/arb-orca-whirlpool/` | untracked locally; later present on moved `origin/main` `03c5fb9` |
| `crates/arb-pump/` | same |
| `crates/arb-math/src/wide.rs` | untracked locally; `9e7238b` `arb-math` has no `wide` module |
| `crates/arb-strategy/src/segments.rs` | untracked locally |
| `crates/arb-strategy/src/clmm_dlmm.rs` | untracked; **not** on `9e7238b` |
| `crates/arb-strategy/src/marginal_stepper.rs` | untracked; **not** on `9e7238b` |
| `apps/bot/examples/segment_mainnet_readonly.rs` | untracked locally |
| `docs/audit/MAIN_KNOWLEDGE_GAP_REPORT.md` | untracked; **not** on `9e7238b` |
| `main-knowledge/` | untracked; **not** authority |
| `docs/research/MAIN-KNOWLEDGE-CORRECTION-PLAN.md` | appeared untracked during this pass; not created by this audit |
| Modified crates listed in `git status` | dirty; **not** used as baseline evidence |

Working-tree `Cargo.toml` already lists `arb-orca-whirlpool` and `arb-pump`. That is dirty-tree / later-main state, not `9e7238b`.

Working-tree `crates/arb-math/src/lib.rs` has `mod wide;`. Locked SHA does not.

### 3.3 Source-pin matrix (`9e7238b`)

| Protocol | Adapter path | Upstream | Claimed SHA/rev | Cargo.lock evidence | Docs claim | Mismatch? |
| --- | --- | --- | --- | --- | --- | --- |
| Meteora DLMM `lb_clmm` | `crates/arb-meteora-dlmm` | `https://github.com/MeteoraAg/dlmm-sdk` `commons` | `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1` | `commons` git source with that rev | KB README, `SDK_SOURCE_INDEX.md`, `docs/DLMM_QUOTE_ENGINE.md` | No mismatch on the pin itself. On-chain program source is still unpublished; KB says nothing is `VERIFIED_ON_CHAIN` until `ON_CHAIN_VALIDATION.md` runs. |
| Kamino KLend | `crates/arb-kamino-klend` | `https://github.com/Kamino-Finance/klend` `klend-interface` | `c3258aaab68c1820fb0e34cab33d0d5e09ebf118` | lock source with that rev; crate version `0.12.0` | `docs/FLASH_LOAN_EXECUTION.md` | No pin mismatch. GitHub shows this commit as klend `1.28.1` / interface publish nearby. |
| Raydium CPMM | `crates/arb-raydium` source port | `raydium-io/raydium-cp-swap` | comment `3d691227` | **no** git dependency; local port | `docs/knowledge/protocols/raydium/README.md` | Pin is a comment, not a Cargo.lock git rev. Full SHA resolved online as `3d69122790e97cd6aff24e8ba95940793773f58c`. |
| Raydium CLMM | `crates/arb-raydium` source port | `raydium-io/raydium-clmm` | comment `6d7a0f82` | **no** git dependency; local port | same README | Comment pin only. Full SHA resolved online as `6d7a0f82d2f293c553c69aaf943377367c6c4cc6`. |
| Meteora DAMM v2 | `crates/arb-damm-v2` | `MeteoraAg/damm-v2` `cp-amm` (comments) | **no commit pin** | no git source | crate comments name `programs/cp-amm/src` | **Yes.** Implementation is a local port with no locked upstream revision. |

Online pin checks (2026-12-20):

- `1532e54` exists on `MeteoraAg/dlmm-sdk` (`ci: add package audit checks (#330)`).
- `c3258aa` exists on `Kamino-Finance/klend` (`Prepare release 1.28.1 (#97)`).
- Raydium prefixes resolve as above.

### 3.4 Plan function table → symbols on `9e7238b`

Plan sources: solana-info `HFT-FUNCTION-CATALOG.md`, `PROTOCOL-QUOTE-MATH.md`, `ATOMIC-ARBITRAGE-AND-FEE-LEDGER.md`.

| Catalog / plan function | Locked-SHA symbol | Status |
| --- | --- | --- |
| `mul_div_floor` / `mul_div_ceil` | `arb-math` `lib.rs:70` / `:80` | Present |
| CPMM exact-in | `cpmm_swap_base_input` `cpmm.rs:246`; adapter `quote_exact_in` `:782` | Present |
| CLMM walk | `compute_swap_step`, `clmm_swap_exact_base_input`, `get_sqrt_price_at_tick` | Present |
| DAMM v2 concentrated / compounding | `swap_concentrated` `:41`, `swap_compounding` `:128`, `fee_on_amount` `:448` | Present |
| DLMM quote | `MeteoraDlmmAdapter::quote_exact_in` `:1591` via pinned `commons::quote_exact_in` | Present |
| Kamino flash fee | `calculate_origination_fee` `arb-kamino-klend/src/lib.rs:164`; `arb_math::kamino_flash_loan_fee` | Present |
| Cycle search / sizing | `bellman_best_cycle`, `optimize_loan_amount`, `optimal_single_bin_borrow` | Present |
| Fee ledger / costs | `evaluate_loop` `:335`, `required_final_leg_output`, `priority_fee_total_lamports` | Present |
| Token-2022 fee | Raydium `transfer_fee` `:273`; strategy `token2022_transfer_fee_ceil` `:155` | Present |
| `quote_exact_out` | none in `crates/` | Absent, as catalog says |
| `QuoteRequest` | none in `9e7238b` | Absent. Do not add a duplicate public type in this pass. |

### 3.5 Out of scope protocols on `9e7238b`

No dedicated crate or `quote_exact_in` implementation for: Raydium AMM v4, Stable AMM, LaunchLab, Meteora DBC, DLMM Pro, DAMM v1, Orca Whirlpool, Pump.fun. Catalog statement that those are unimplemented is **confirmed** on the locked SHA.

### 3.6 Existing tests map (existence, not a claim they all passed)

On `9e7238b`:

- `crates/arb-math/tests/fixed_semantics.rs`, `u256_oracle.rs`, plus inline `arb-math` tests
- `crates/arb-protocol-interface` inline tests
- `crates/arb-types` inline tests
- `crates/arb-config/tests/pins.rs`
- `crates/arb-damm-v2/tests/fixtures.rs`, `marginal_rate.rs`
- `crates/arb-kamino-klend/tests/fixtures.rs`
- `crates/arb-meteora-dlmm/tests/fixtures.rs`, `live_slot_vector.rs`, `sdk_historical_vector.rs`
- `crates/arb-raydium/src/clmm_math/tests.rs`
- `crates/arb-strategy/tests/composition.rs`
- `crates/arb-tx/tests/compose.rs`
- `apps/bot/src/scanner/scan_multi/tests.rs`

Tests actually run in this pass are listed in §7.

## 4. Step 1 — shared quote / fee / provenance contract

### 4.1 `arb-math` helpers and rounding

Locked `crates/arb-math/src/lib.rs`:

- Checked integer helpers; 256-bit `mul_div_floor` / `mul_div_ceil` (`:70`, `:80`).
- Division by zero is typed `MathError::DivByZero`.
- Kamino SF60 rounding is ties away from zero (`round_sf60`).
- `kamino_flash_loan_fee` rejects the `u64::MAX` disabled sentinel and `fee >= amount`.
- No `f32`/`f64` in the helper API. One test constructs an SF60 fixture with `f64` (`kamino_fee_matches_reference_examples`); that is test-only.

`9e7238b` does **not** include `wide.rs`. Dirty tree does.

### 4.2 `ProtocolQuote` / `DexAdapter`

`crates/arb-protocol-interface/src/lib.rs` on `9e7238b`:

- `ProtocolQuote` at `:43`.
- `DexAdapter` at `:388`.
- Sole quote method: `quote_exact_in(pool, view, amount_in, swap_for_y)` at `:431`.
- No `QuoteRequest`. No `quote_exact_out`.

`ProtocolQuote` fields present: `amount_out`, `consumed_input`, `fee`, `fee_mint`, `protocol_fee`, `creator_fee`, `creator_fee_mint`, `creator_fee_on_output`, `input_transfer_fee`, `output_transfer_fee`, `execution_price_x64`, `price_impact_bps`, `next_initialized_tick`, `swap_for_y`, `end_bin`, `traversed_aux_accounts`, `required_accounts`, `provenance`.

Helpers: `output_before_output_transfer_fee` `:111`, `gross_trade_fee` `:125`, `fee_on_input` `:139`. Comments state fee ledger fields are allocations, not extra debits.

**Absent vs plan normalized quote:** `mint_in` / `mint_out`, `amount_mode`, `requested_amount_raw`, `fee_rate_precision`, referral/host fee, `hook_accounts`, writable flags, lookup-table candidates, SDK/program version, explicit `unknown` fee sentinels. Fee fields are `u64`; unknown cannot be distinguished from zero.

`9e7238b` `ProtocolQuote` has **no** `spot_price_x64`. Later dirty/main trees may differ; that was not used as baseline.

### 4.3 `QuoteProvenance`, `FeeLedger`, `FeeComponent`

`crates/arb-types/src/lib.rs` on `9e7238b`:

- `FeeComponent` `:219`
- `FeeLedger` `:255`
- `QuoteProvenance` `:320` with `slot`, `provider`, `account_digests`, `computed_at_ns`

`QuoteProvenance::from_snapshots` sets `provider` to the constant `"snapshot-view"` and uses `clock.slot`, not each snapshot's provider. Digests are FNV-1a 64-bit (`AccountSnapshot::data_digest`), documented as not a security hash.

`FeeLedger::add` skips `raw == 0`. That is correct for a real zero fee, and it also hides a missing/unknown fee if an adapter stored unknown as zero.

`FeeComponent` comment: some entries are already embedded in net quote output; only independent external costs may be subtracted from profit.

### 4.4 Can adapters return executable quotes with unknown fee, missing accounts, or ambiguous units?

**Missing accounts:** adapters call `view.require(...)` when building `required_accounts` digests. DLMM missing bin arrays / bitmap extension reject. DAMM mint TLV decode on `9e7238b` uses `get_extension_types().map_err` (`lib.rs:263`), not fail-open `unwrap_or_default`. The older gap-report claim of DAMM `unwrap_or_default` is **refuted on this SHA**.

**Unknown / omitted diagnostic fields that still return `Ok(ProtocolQuote)`:**

| Adapter | `quote_exact_in` | `price_impact_bps` | `execution_price_x64` | Evidence |
| --- | --- | --- | --- | --- |
| DLMM | `:1591` | computed, may be `None` if spot/exec missing | computed | return `:1756-1778` |
| CLMM | `:904` | computed via `clmm_price_impact_bps` | computed | `:1041-1059` |
| CPMM | `:782` | **always `None`** | **always `None`** | `:894-895` |
| DAMM v2 | `:845` | **always `None`** | **always `None`** | `:921-922` |
| Kamino | `:726` | n/a | n/a | always `Err`: not a swap venue |

**P1 — CPMM/DAMM quotes are successful with unknown price impact, then admission fail-closes.**  
`RiskGate` calls `check_price_impact_bps` on both legs (`arb-strategy/src/risk.rs:543-547`). `check_price_impact_bps` (`:445-469`) rejects `None` as `PriceImpactUnavailable`. Scanner candidate selection also requires the guard (`apps/bot/src/scanner/scan_multi/evaluation.rs:631-643`). Catalog claim that unknown impact is rejected rather than treated as zero is **confirmed**. Consequence: a CPMM or DAMM leg cannot pass the locked-SHA impact gate. Composition tests that admit a plan use real DLMM adapters, which populate impact.

**Fee units:** `amount_out` is documented as net of output-side protocol and Token-2022 fees. `consumed_input` is gross debit. CPMM sets `fee_mint` to the input mint (`cpmm.rs` quote return). DLMM/DAMM/CLMM set `fee_mint` from fee-on-input vs fee-on-output. Creator fee is a separate mint. Residual ambiguity: `ProtocolQuote` itself does not carry input/output mint pubkeys; callers must already know direction.

**Raydium `transfer_fee`:** missing `TransferFeeConfig` returns `Ok(0)` (`lib.rs:280-284`). That matches “no extension ⇒ zero fee” if `get_extension` errors only when absent. A corrupt extension that fails `get_extension` after unpack would also become zero. Severity P2 pending confirmation of the SPL error path.

**DAMM `creator_fee: 0`:** hardcoded on the quote return (`lib.rs:916`). If DAMM v2 has no creator-fee field this is a real zero; it is not an `unknown` marker.

### 4.5 Double-subtraction at strategy/cost boundary

`evaluate_loop` on `9e7238b` (`crates/arb-strategy/src/lib.rs:364-371`):

```text
gross = leg_b.amount_out - total_repayment
net   = gross - converted lamport costs
```

Comment: DEX/transfer fee ledger entries are diagnostic only. Ledger is filled after net is computed (`:373+`). Multi-hop `graph.rs:436-439` uses the same pattern: final `amount_out - repayment - lamport costs`.

`composition.rs` test `dex_fee_ledger_is_observability_only_and_never_double_subtracted` passed on the locked worktree.

Residual risk: `FeeLedger::total_for(mint)` sums every component for that mint, including embedded DEX fees. Current profit math does not subtract `total_for`. A future caller that did would double-count. `risk.rs:522` uses `total_lamports()`, which only counts lamport-denominated components.

Catalog `net_profit` claim is **confirmed** for the locked evaluate/graph paths.

### 4.6 Plan required quote input/output fields vs locked contract

| Plan field (`PROTOCOL-QUOTE-MATH.md` / fee-ledger doc) | Locked `ProtocolQuote` | Gap |
| --- | --- | --- |
| mint_in, mint_out | not on quote; `swap_for_y` + caller mint knowledge | P2 |
| amount_mode ExactIn/ExactOut | exact-in only | P2 (exact-out unimplemented by design today) |
| requested / consumed input | `consumed_input` | requested amount is the call argument, not a quote field |
| output before / after transfer fee | `amount_out` + `output_transfer_fee`; helper reconstructs before | Partial |
| pool fee, fee token, fee_on_input, fee_rate_precision | `fee` + `protocol_fee` + `fee_mint`; `fee_on_input()` derived; **no precision field** | P2 |
| protocol / creator allocations | present | OK for CPMM creator; DAMM/DLMM/CLMM creator stored 0 |
| Token-2022 in/out fees | present | OK |
| hook accounts | not on quote; adapters reject hooks | P2 |
| price impact, end price, slippage | impact optional; no end price; no slippage field | P1 where impact is always `None` |
| required accounts, writable flags, LUTs | required + traversed aux; no writable/LUT fields | P2 |
| context slot, account hashes | `provenance.slot` + FNV digests | Partial |
| SDK/program version | not on quote | P2 |
| unknown fee ≠ zero | `u64` zero | P1 contract gap vs plan text |

### 4.7 Canary runbook vs `Config::default`

**Confirmed contradiction on `9e7238b`.**

- `crates/arb-config/src/lib.rs` `Config::default`: `AppMode::Shadow`, `SignerBackend::Disabled`, `enable_live_submit: false` (`:691-703`).
- `docs/runbooks/canary-mainnet.md:3-6`: “Operator approval on 2026-12-09 set the code default to `AppMode::Production` and `enable_live_submit=true`.”

README on `9e7238b` says defaults remain fail-closed. The canary runbook disagrees with code. This pass did not change either file.

## 5. Plan claims confirmed vs refuted

| Claim | Result |
| --- | --- |
| origin/main = `9e7238b` at lock time | Confirmed at start; **refuted at end of pass** (`origin/main` = `03c5fb9`) |
| local main = `ac23ca3` behind 3, dirty ~81 files | Confirmed at start |
| solana-info HEAD = `9226d41` | Confirmed |
| `ProtocolQuote` exists; `QuoteRequest` does not; API is `quote_exact_in` | Confirmed on `9e7238b` |
| `QuoteProvenance`: slot, provider, account_digests, computed_at_ns | Confirmed |
| DLMM commons pin `1532e540…` | Confirmed in Cargo.toml + lock |
| klend-interface pin `c3258aaa…` | Confirmed |
| Raydium comment pins `3d691227` / `6d7a0f82` | Confirmed as comments, not lock git revs |
| DAMM v2 has no commit pin | Confirmed |
| Canary runbook may contradict fail-closed defaults | **Confirmed** |
| Catalog: exact-out absent; DBC/LaunchLab/DLMM Pro/DAMM v1 absent | Confirmed on `9e7238b` |
| Catalog: `evaluate_loop` does not subtract pool fees twice | Confirmed |
| Catalog: unknown impact rejected, not treated as zero | Confirmed |
| Gap report: DAMM TLV `unwrap_or_default` fail-open | **Refuted on `9e7238b`** (`map_err` at `lib.rs:263`) |
| Discovery inventory “Orca/Pump/wide/segments are dirty extras vs origin/main” | True vs **locked** `9e7238b`. After `origin/main` moved, some of those paths exist on later main; they remain untracked relative to local HEAD `ac23ca3`. |

## 6. Findings by severity

### P1

1. **CPMM and DAMM v2 quotes always set `price_impact_bps: None`**, while risk/scanner admission rejects unknown impact. Evidence: `cpmm.rs:895`, DAMM `lib.rs:922`, `risk.rs:445-469` and `:543-547`, scanner `evaluation.rs:631-643`.
2. **Fee fields cannot represent unknown.** Plan requires unknown ≠ silent zero. `ProtocolQuote` uses `u64`.
3. **Canary runbook vs `Config::default` contradiction** (`canary-mainnet.md:3-6` vs `arb-config/src/lib.rs:691-703`).
4. **DAMM v2 has no upstream commit pin.** Local port cannot be re-verified against a locked revision.

### P2

1. `QuoteProvenance.provider` is always `"snapshot-view"`.
2. Account digests are FNV-1a 64, not cryptographic hashes.
3. Plan fields missing from `ProtocolQuote` (mints, amount mode, fee precision, hooks, writable flags, LUTs, SDK version, end price, slippage).
4. Raydium/DAMM/DLMM/CLMM `creator_fee` handling is inconsistent; DAMM/DLMM/CLMM store `0`.
5. Raydium `transfer_fee` maps `get_extension` error to `Ok(0)`.
6. DLMM `end_bin` stays `None` because `commons::SwapExactInQuote` does not expose it (`lib.rs:1771-1774`).
7. Raydium pins are comments, not Cargo git dependencies.

### Documentation / operational

- Locked SHA README is fail-closed; canary runbook is not.
- `origin/main` moved during the audit; later plan docs (`docs/18-solana-info-knowledge-implementation-plan.md`) are **not** on `9e7238b`.

## 7. Commands run and actual results

Inspection (locked SHA):

- `git rev-parse HEAD` / `origin/main` / solana-info HEAD
- `git show 9e7238b:Cargo.toml`, `Cargo.lock`, adapter sources, strategy, config, runbooks
- `git grep` on `9e7238b` for quote/fee/pin symbols
- `git worktree add --detach $TEMP\solana-hft-audit-9e7238b 9e7238b`

Worktree `HEAD` = `9e7238b6e52691cbc787876800f4fae7530fa2b0`.

| Command | Tree | Result |
| --- | --- | --- |
| `cargo fmt --all -- --check` | locked worktree `9e7238b` | exit 0 |
| `cargo test -p arb-math --locked --offline` | locked worktree | 16 unit + 4 fixed_semantics + 4 u256_oracle = **24 passed** |
| `cargo test -p arb-protocol-interface --locked --offline` | locked worktree | **7 passed** |
| `cargo test -p arb-types --locked --offline` | locked worktree | **5 passed** |
| `cargo test -p arb-strategy --test composition --locked --offline` | locked worktree | **32 passed** |

Not run: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, dirty-tree tests, live submit, Devnet land, mainnet.

Dirty-tree tests were **not** used as baseline evidence.

## 8. Files written

- `docs/audit/KNOWLEDGE_DRIVEN_STEP0_STEP1.md` (this report, new file)
- `C:\Users\azoozz\.cursor\skills\solana-hft-knowledge-parity\SKILL.md` (factory skill; none existed)

No adapter, strategy, config, or existing audit file was edited. No commit. No PR.

## 9. What was not done

- No DLMM/DAMM/Raydium/Kamino math rewrite (Step 2+).
- No on-chain program-binary parity (`ON_CHAIN_VALIDATION.md`).
- No DAMM v2 upstream pin selection.
- No fix for CPMM/DAMM missing price impact.
- No workspace clippy/test.
- No inspection of dirty-tree adapter diffs as baseline.
- Did not read `.env`.
- Did not treat moved `origin/main` `03c5fb9` as authority.
- Did not use untracked `main-knowledge/` as authority.

## 10. Recommended next slice (Step 2 DLMM) and blockers

**Next slice:** Step 2 DLMM quote/fee/account parity against pinned `commons` `1532e540…`, still report-only unless a later prompt authorizes fixes.

**Blockers / prerequisites:**

1. Re-lock authority: decide whether Step 2 stays on `9e7238b` or moves to current `origin/main` `03c5fb9`. Mixing them will invalidate line numbers.
2. Dirty tree still contains overlapping uncommitted adapter/strategy work; Step 2 must keep using `git show <locked>:path` or a clean worktree.
3. DLMM on-chain validation is still open in the KB.
4. Shared contract P1s (CPMM/DAMM impact `None`, unknown-fee representation) sit **above** DLMM and will keep blocking mixed routes even if DLMM quotes stay correct.
5. DAMM pin gap should be scheduled before any DAMM math rewrite.

Step 2 should read DLMM KB README, indexes, and pages `03`/`04`/`05` before any adapter conclusion. This pass did not start that rewrite.
