# Knowledge-driven audit — re-lock to current origin/main

**Date:** 2026-12-20  
**Pass:** read-only re-lock of Step 0 + Step 1, then Step 2 DLMM parity audit (report only).  
**Not in this pass:** adapter rewrites, strategy/tx/settlement changes, live submit, signer, mainnet, `.env` secret reads.

This file is a new audit artifact. It does not overwrite `docs/audit/KNOWLEDGE_DRIVEN_STEP0_STEP1.md` or `docs/audit/MAIN_KNOWLEDGE_GAP_REPORT.md`.

The previous Step 0/1 report was locked to `9e7238b` and is stale until this recheck. All line numbers below are from `git show 03c5fb9:path` / the detached worktree of that SHA.

## 1. Locked scope used

- Authority for SOLANA-HFT code: current `origin/main` after `git fetch origin`.
- Authority for protocol knowledge: `C:\Users\azoozz\Projects\solana-info` at the SHA recorded below. Secondary: SOLANA-HFT `docs/knowledge` **as committed on the locked SHA**. Untracked `main-knowledge/` is **not** authority.
- Dirty working tree preserved. No `git reset` / `checkout` / `stash` / `clean`.
- Tests and `cargo fmt --check` ran on a detached worktree of the locked SHA, not the dirty checkout.
- Gaps are reported. Adapters were not rewritten.

## 2. SHAs verified

| Item | Command | Observed |
| --- | --- | --- |
| SOLANA-HFT local HEAD | `git rev-parse HEAD` | `ac23ca362c6c91a155d081fe79569877e780b474` |
| Previous audit lock | named in prior report | `9e7238b6e52691cbc787876800f4fae7530fa2b0` (`docs: refresh SOLANA-HFT README and documentation index (#109)`, 2026-12-18 11:00:16 +0200) |
| Later SHA named in prior report | `git rev-parse 03c5fb9` | `03c5fb94cd74e3abd3eda443920eb7e8657eba98` |
| **Current `origin/main` after fetch** | `git fetch origin`; `git rev-parse origin/main` | **`03c5fb94cd74e3abd3eda443920eb7e8657eba98`** |
| Current origin/main message / date | `git log -1 --format=... origin/main` | `docs: add solana-info driven HFT implementation plan (#112)` / 2026-12-20 10:33:18 +0200 |
| Local vs origin | `git status -sb` | `main...origin/main [behind 5]` |
| Dirty porcelain at start of this pass | `git status --porcelain` | 91 lines |
| Dirty porcelain at end of this pass | `git status --porcelain` | 96 lines (see §2.1) |
| solana-info HEAD | `git rev-parse HEAD` in solana-info | `9226d41e98b15421129184dc7956f48fd50c42dd` (`docs(knowledge): add HFT function catalog and MCP config`, 2026-12-18 16:58:42 +0200) |
| solana-info dirty? | `git status -sb` in solana-info | dirty working tree; HEAD SHA unchanged from the named pin |
| Clean audit worktree | `git worktree add --detach %TEMP%\solana-hft-audit-03c5fb9 03c5fb9` | HEAD `03c5fb94cd74e3abd3eda443920eb7e8657eba98` |
| Pinned commons checkout | `git rev-parse HEAD` in Cargo git cache `dlmm-sdk-…/1532e54` | `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1` |

`origin/main` did **not** move past `03c5fb9` during this pass. Current origin/main **is** `03c5fb9`. The re-lock is therefore `03c5fb9`, not `9e7238b`.

### 2.1 Commits between `9e7238b` and current origin/main

```
7c454d98c9368598ff926191475ce56716a67987 2026-12-20 10:32:21 +0200 Integrate scanner hydration, analytical sizing and protocol audits (#111)
03c5fb94cd74e3abd3eda443920eb7e8657eba98 2026-12-20 10:33:18 +0200 docs: add solana-info driven HFT implementation plan (#112)
```

`git diff --stat 9e7238b..03c5fb9`: 86 files changed, 10257 insertions, 2034 deletions.

Local `ac23ca3..origin/main` also includes `9e7238b`, `470fb46`, and `a0a624e` (the three commits local `main` was already behind before #111/#112).

### 2.2 Dirty-tree preservation note

This pass did not edit adapter, strategy, config, README, AGENTS, or existing audit files in the dirty checkout. The only workspace file written here is this new report.

During the pass, dirty porcelain grew from 91 to 96 lines. Newly dirty paths vs the conversation-start snapshot, **not written by this audit**:

- `M AGENTS.md`
- `M README.md`
- `M Solana-DeFi-Knowledge/01-KAMINO/flash-loans.md`
- `M docs/10-bot-operations.md`
- `M docs/research/source-register.md`

Those concurrent dirty changes were left untouched and were **not** used as baseline evidence.

## 3. Step 0 — baseline inventory on `03c5fb9`

### 3.1 Workspace crates on locked SHA `03c5fb9`

From `git show 03c5fb9:Cargo.toml` members:

`arb-types`, `arb-errors`, `arb-math`, `arb-config`, `arb-provider`, `arb-ingestion`, `arb-state`, `arb-protocol-interface`, `arb-meteora-dlmm`, `arb-damm-v2`, `arb-raydium`, **`arb-orca-whirlpool`**, **`arb-pump`**, `arb-kamino-klend`, `arb-strategy`, `arb-tx`, `arb-executor`, `apps/bot`, `vendor/solana-secp256r1-program`.

`git ls-tree -d 03c5fb9 crates/` matches that list.

**Changed vs `9e7238b`:** Orca and Pump crates are now committed members. Both adapters refuse every quote (`quote_enabled: false`).

`arb-math` on `03c5fb9` has `src/lib.rs` **and** `src/wide.rs` (`lib.rs:10` `mod wide;`).

`arb-strategy/src` on `03c5fb9` includes **`segments.rs`**. It does **not** include `clmm_dlmm.rs` or `marginal_stepper.rs`.

`03c5fb9` contains `apps/bot/examples/segment_mainnet_readonly.rs` and `docs/audit/MAIN_KNOWLEDGE_GAP_REPORT.md`. Those were untracked extras vs `9e7238b`; they are committed on current main. This pass did not treat `MAIN_KNOWLEDGE_GAP_REPORT.md` as protocol authority and did not edit it.

`docs/18-solana-info-knowledge-implementation-plan.md` is on `03c5fb9` and still names baseline `9e7238b` (`:6`). That plan text is stale relative to current main.

### 3.2 Dirty-tree extras — NOT baseline

Uncommitted / untracked on local HEAD `ac23ca3` (preserved, not audited as baseline):

| Path | Status vs current `origin/main` `03c5fb9` |
| --- | --- |
| Modified crates/docs listed in `git status` | dirty local edits; **not** used as baseline |
| `crates/arb-orca-whirlpool/` | untracked vs local HEAD; **present on `03c5fb9`** |
| `crates/arb-pump/` | untracked vs local HEAD; **present on `03c5fb9`** |
| `crates/arb-math/src/wide.rs` | untracked vs local HEAD; **present on `03c5fb9`** |
| `crates/arb-strategy/src/segments.rs` | untracked vs local HEAD; **present on `03c5fb9`** |
| `apps/bot/examples/segment_mainnet_readonly.rs` | untracked vs local HEAD; **present on `03c5fb9`** |
| `docs/audit/MAIN_KNOWLEDGE_GAP_REPORT.md` | untracked vs local HEAD; **present on `03c5fb9`** |
| `crates/arb-strategy/src/clmm_dlmm.rs` | untracked; **not** on `03c5fb9` |
| `crates/arb-strategy/src/marginal_stepper.rs` | untracked; **not** on `03c5fb9` |
| `docs/audit/KNOWLEDGE_DRIVEN_STEP0_STEP1.md` | untracked; prior report |
| `docs/research/MAIN-KNOWLEDGE-CORRECTION-PLAN.md` | untracked; not authority |
| `main-knowledge/` | untracked; **not** authority |
| `.mcp.json`, `.worktree-hotpath/`, `.worktree-pr97-measurement/` | untracked local extras |

### 3.3 Source-pin matrix (`03c5fb9`)

| Protocol | Adapter path | Upstream | Claimed SHA/rev | Cargo.lock evidence | Docs claim | Mismatch? |
| --- | --- | --- | --- | --- | --- | --- |
| Meteora DLMM `lb_clmm` | `crates/arb-meteora-dlmm` | `https://github.com/MeteoraAg/dlmm-sdk` `commons` | `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1` | `Cargo.lock:1659` git source with that rev | KB README, `SDK_SOURCE_INDEX.md`, `docs/DLMM_QUOTE_ENGINE.md` | Pin itself unchanged vs `9e7238b`. KB README says the pin is also in workspace `Cargo.toml`; workspace `Cargo.toml` on this SHA does **not** declare `commons`. On-chain program source is still unpublished; KB says nothing is `VERIFIED_ON_CHAIN` until `ON_CHAIN_VALIDATION.md` runs. |
| Kamino KLend | `crates/arb-kamino-klend` | `https://github.com/Kamino-Finance/klend` `klend-interface` | `c3258aaab68c1820fb0e34cab33d0d5e09ebf118` | lock source with that rev; crate version `0.12.0` | `docs/FLASH_LOAN_EXECUTION.md:24` | No pin mismatch. Unchanged vs `9e7238b`. |
| Raydium CPMM | `crates/arb-raydium` source port | `raydium-io/raydium-cp-swap` | comment `3d691227` (`lib.rs:10`, `cpmm.rs:5`) | **no** git dependency; local port | `docs/knowledge/protocols/raydium/README.md` | Pin is still a comment, not a Cargo.lock git rev. Full SHA previously resolved as `3d69122790e97cd6aff24e8ba95940793773f58c`. |
| Raydium CLMM | `crates/arb-raydium` source port | `raydium-io/raydium-clmm` | comment `6d7a0f82` (`lib.rs:11`, `clmm.rs:4`) | **no** git dependency; local port | same README | Comment pin only. Full SHA previously resolved as `6d7a0f82d2f293c553c69aaf943377367c6c4cc6`. |
| Meteora DAMM v2 | `crates/arb-damm-v2` | `MeteoraAg/damm-v2` `cp-amm` (comments) | **no commit pin** | no git source | crate comments name `programs/cp-amm/src` | **Yes.** Still a local port with no locked upstream revision. |
| Orca Whirlpool | `crates/arb-orca-whirlpool` | none pinned | none | no whirlpool git dep | crate description: incomplete until a pinned SDK revision is differential-tested | Fail-closed stub. Not a quoting venue. |
| Pump.fun | `crates/arb-pump` | none pinned | none | no pump git dep | crate description: incomplete until a pinned program revision is differential-tested | Fail-closed stub. Not a quoting venue. |

DLMM commons pin on the new SHA: `crates/arb-meteora-dlmm/Cargo.toml:14` = `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1`. Confirmed.

### 3.4 Plan function table → symbols on `03c5fb9`

Plan sources: solana-info `HFT-FUNCTION-CATALOG.md`, `PROTOCOL-QUOTE-MATH.md`, `ATOMIC-ARBITRAGE-AND-FEE-LEDGER.md`. Catalog still lives only in solana-info.

| Catalog / plan function | Locked-SHA symbol | Status |
| --- | --- | --- |
| `mul_div_floor` / `mul_div_ceil` | `arb-math` `lib.rs:74` / `:84` | Present (line shift vs `9e7238b` `:70`/`:80` because `mod wide`) |
| CPMM exact-in | `cpmm_swap_base_input` `cpmm.rs:246`; adapter `quote_exact_in` `:796` | Present |
| CLMM walk | `compute_swap_step` `swap_step.rs:23`, `clmm_swap_exact_base_input` `swap.rs:244`, `get_sqrt_price_at_tick` `tick_math.rs:14` | Present |
| DAMM v2 concentrated / compounding | `swap_concentrated` `:41`, `swap_compounding` `:128`, `fee_on_amount` `:448` | Present |
| DLMM quote | `MeteoraDlmmAdapter::quote_exact_in` `:1903` via pinned `commons::quote_exact_in` | Present (was `:1591` on `9e7238b`) |
| Kamino flash fee | `calculate_origination_fee` `arb-kamino-klend/src/lib.rs:164`; `arb_math::kamino_flash_loan_fee` `:135` | Present |
| Cycle search / sizing | `bellman_best_cycle` `graph.rs:535`, `optimize_loan_amount` `optimizer.rs:233`, `optimal_single_bin_borrow` `single_bin.rs:118` | Present |
| Fee ledger / costs | `evaluate_loop` `lib.rs:335`, `required_final_leg_output` `tx_limits.rs:118`, `priority_fee_total_lamports` `priority_fee.rs:43` | Present |
| Token-2022 fee | Raydium `transfer_fee` `lib.rs:309`; strategy `token2022_transfer_fee_ceil` `costs.rs:155` | Present |
| `quote_exact_out` | none in `crates/` | Absent |
| `QuoteRequest` | none in `03c5fb9` | Absent |

### 3.5 Out of scope / unimplemented quoting on `03c5fb9`

No working `quote_exact_in` implementation for: Raydium AMM v4, Stable AMM, LaunchLab, Meteora DBC, DLMM Pro, DAMM v1.

Orca Whirlpool and Pump.fun now have crates, but both `quote_exact_in` methods refuse (`arb-orca-whirlpool/src/lib.rs:78-87`, `arb-pump/src/lib.rs:77-86`). Catalog statement that those products are unimplemented as quoting venues remains true. Inventory docs that still omit the crates are stale: `docs/knowledge/dysnix/SOLANA_HFT_ARCHITECTURE.md:11` and `ARBITRAGE_PLAYBOOK.md:15` list members without Orca/Pump.

### 3.6 Existing tests map (existence, not a claim they all passed)

On `03c5fb9`:

- `crates/arb-math/tests/fixed_semantics.rs`, `u256_oracle.rs`, plus inline `arb-math` tests including `wide::tests`
- `crates/arb-protocol-interface` inline tests
- `crates/arb-types` inline tests
- `crates/arb-damm-v2/tests/fixtures.rs`, `marginal_rate.rs`
- `crates/arb-kamino-klend/tests/fixtures.rs`
- `crates/arb-meteora-dlmm/tests/fixtures.rs`, `live_slot_vector.rs`, `sdk_historical_vector.rs`
- `crates/arb-raydium/src/clmm_math/tests.rs`
- `crates/arb-strategy/tests/composition.rs`
- `crates/arb-tx/tests/compose.rs`

Tests actually run in this pass are listed in §8.

## 4. Step 1 — shared quote / fee / provenance contract on `03c5fb9`

### 4.1 `arb-math` helpers and rounding

Locked `crates/arb-math/src/lib.rs`:

- Checked integer helpers; 256-bit `mul_div_floor` / `mul_div_ceil` (`:74`, `:84`).
- `mod wide;` at `:10`. `wide.rs` has no `f32`/`f64` (repo search on the worktree).
- `kamino_flash_loan_fee` at `:135`.
- New helpers used by adapters: `price_impact_bps_from_prices` `:293`.

### 4.2 `ProtocolQuote` / `DexAdapter`

`crates/arb-protocol-interface/src/lib.rs` on `03c5fb9`:

- `ProtocolQuote` at `:43`.
- **New vs `9e7238b`:** `spot_price_x64: Option<u128>` at `:75`.
- `price_impact_bps` at `:77`.
- `DexAdapter` at `:390`.
- Sole quote method: `quote_exact_in` at `:433`.
- No `QuoteRequest`. No `quote_exact_out`.
- `build_swap_instruction` comment `:514-518`: `min_amount_out` is the minimum **net** amount credited to the user; adapters translate only when the on-chain instruction compares a different amount.

Helpers: `output_before_output_transfer_fee` `:113`, `gross_trade_fee` `:127`, `fee_on_input` `:141`.

**Still absent vs plan normalized quote:** `mint_in` / `mint_out`, `amount_mode`, `requested_amount_raw`, `fee_rate_precision`, referral/host fee, `hook_accounts`, writable flags, lookup-table candidates, SDK/program version, explicit `unknown` fee sentinels. Fee fields remain `u64`.

### 4.3 `QuoteProvenance`, `FeeLedger`, `FeeComponent`

`crates/arb-types/src/lib.rs` on `03c5fb9` (same lines as `9e7238b`):

- `FeeComponent` `:219`
- `FeeLedger` `:255`
- `FeeLedger::add` skips `raw == 0` (`:268-271`)
- `QuoteProvenance` `:320`
- `from_snapshots` sets `provider` to `"snapshot-view"` (`:340`)

### 4.4 Adapter quote diagnostics and fail-closed behavior

**Missing accounts:** adapters still call `view.require(...)`. DAMM mint TLV decode still uses `get_extension_types().map_err` (`lib.rs:259-263`), not fail-open `unwrap_or_default`. Older gap-report `unwrap_or_default` claim remains **refuted**.

| Adapter | `quote_exact_in` | `price_impact_bps` | `execution_price_x64` | Evidence |
| --- | --- | --- | --- | --- |
| DLMM | `:1903` | computed; may be `None` if spot/exec missing | computed | return `:2051-2074` |
| CLMM | `:961` | computed via `clmm_price_impact_bps` | computed | `:1095-1123` |
| CPMM | `:796` | **computed** via `cpmm_execution_metrics` | computed | `:577-588`, `:863-864`, `:911-913` |
| DAMM v2 | `:909` | **computed** from execution vs marginal spot | computed | `:968-976`, `:995-997` |
| Orca | `:78` | n/a | n/a | always `Err`: incomplete |
| Pump | `:77` | n/a | n/a | always `Err`: incomplete |
| Kamino | `:988` | n/a | n/a | always `Err`: not a swap venue |

DAMM fixture asserts `quote.price_impact_bps.is_some()` (`tests/fixtures.rs:333`).

**Raydium `transfer_fee`:** still maps `get_extension::<TransferFeeConfig>()` error to `Ok(0)` (`lib.rs:316-321`). A new sibling `transfer_fee_schedule` (`:272-304`) fail-closes on unpack/TLV errors and returns `Ok(None)` only when `TransferFeeConfig` is absent. Quote paths still call `transfer_fee`, not the stricter helper (`cpmm.rs:819`, CLMM `:984`).

**DAMM `creator_fee: 0`:** still hardcoded (`lib.rs:990`).

### 4.5 Double-subtraction at strategy/cost boundary

`evaluate_loop_with_directions` on `03c5fb9` (`crates/arb-strategy/src/lib.rs:390-397`):

```text
gross = leg_b.amount_out - total_repayment
net   = gross - converted lamport costs
```

Comment: DEX/transfer fee ledger entries are diagnostic only. Ledger is filled after net is computed (`:399+`). Multi-hop `graph.rs:441-444` uses the same pattern.

`composition.rs` test `dex_fee_ledger_is_observability_only_and_never_double_subtracted` (`:590`) passed on the locked worktree.

Residual risk unchanged: `FeeLedger::total_for(mint)` still sums embedded DEX fees. Current profit math does not subtract `total_for`.

### 4.6 Plan required quote fields vs locked contract

| Plan field | Locked `ProtocolQuote` | Gap |
| --- | --- | --- |
| mint_in, mint_out | not on quote | P2 still true |
| amount_mode ExactIn/ExactOut | exact-in only | P2 still true |
| requested / consumed input | `consumed_input` | requested amount is the call argument |
| output before / after transfer fee | `amount_out` + `output_transfer_fee` | Partial |
| pool fee, fee token, fee_on_input, fee_rate_precision | present except **no precision field** | P2 still true |
| protocol / creator allocations | present | DAMM/DLMM/CLMM creator stored 0 |
| Token-2022 in/out fees | present | OK |
| hook accounts | not on quote; adapters reject hooks | P2 still true |
| price impact, end price, slippage | impact now populated by CPMM/DAMM when prices exist; `spot_price_x64` added; no end price; no slippage field | previous P1 “always None” **fixed**; remaining optional-None and missing plan fields stay P2 |
| required accounts, writable flags, LUTs | required + traversed aux; no writable/LUT fields | P2 still true |
| context slot, account hashes | `provenance.slot` + FNV digests | Partial |
| SDK/program version | not on quote | P2 still true |
| unknown fee ≠ zero | `u64` zero | P1 contract gap still true |

### 4.7 Canary runbook vs `Config::default`

**Still confirmed on `03c5fb9`.**

- `crates/arb-config/src/lib.rs` `Config::default`: `AppMode::Shadow`, `SignerBackend::Disabled`, `enable_live_submit: false` (`:697-709`).
- `docs/runbooks/canary-mainnet.md:3-6`: “Operator approval on 2026-12-09 set the code default to `AppMode::Production` and `enable_live_submit=true`.”
- README on `03c5fb9` says defaults remain fail-closed.
- DLMM `IMPLEMENTATION_GAP_ANALYSIS.md:28` still claims `Config::default` is Production with `enable_live_submit=true`. That sentence is stale vs code.

## 5. Previous P1/P2 rechecked on `03c5fb9`

### Previous P1

| # | Previous finding (`9e7238b`) | Status on `03c5fb9` | New evidence |
| --- | --- | --- | --- |
| P1.1 | CPMM and DAMM quotes always set `price_impact_bps: None`, then admission fail-closes | **Fixed** as “always None”. Residual: impact remains `Option` and risk still rejects `None`. | CPMM `cpmm.rs:577-588` and `:863-913`; DAMM `lib.rs:968-997`; risk `risk.rs:445-469` and `:543-547`; scanner `evaluation.rs:639-649` |
| P1.2 | Fee fields cannot represent unknown (`u64` zero) | **Still true** | `ProtocolQuote` fee fields remain `u64` (`lib.rs:53-71`) |
| P1.3 | Canary runbook vs `Config::default` | **Still true** | `canary-mainnet.md:3-6` vs `arb-config/src/lib.rs:697-709` |
| P1.4 | DAMM v2 has no upstream commit pin | **Still true** | `crates/arb-damm-v2/Cargo.toml` has no git rev; comments name `MeteoraAg/damm-v2` without a SHA |

### Previous P2

| # | Previous finding | Status on `03c5fb9` | New evidence |
| --- | --- | --- | --- |
| P2.1 | `QuoteProvenance.provider` always `"snapshot-view"` | **Still true** | `arb-types/src/lib.rs:340` |
| P2.2 | Account digests are FNV-1a 64 | **Still true** | same provenance path; `AccountSnapshot::data_digest` |
| P2.3 | Plan fields missing from `ProtocolQuote` | **Changed / partially improved** | `spot_price_x64` added at `:75`. Mints, amount mode, fee precision, hooks, writable flags, LUTs, SDK version, end price, slippage still absent |
| P2.4 | creator_fee handling inconsistent; DAMM/DLMM/CLMM store `0` | **Still true** | DAMM `:990`, DLMM `:2057`, CLMM `:1109` |
| P2.5 | Raydium `transfer_fee` maps `get_extension` error to `Ok(0)` | **Still true** | `arb-raydium/src/lib.rs:316-321`. Stricter `transfer_fee_schedule` exists at `:272` but quote path does not use it |
| P2.6 | DLMM `end_bin` stays `None` | **Still true** | `arb-meteora-dlmm/src/lib.rs:2067-2070`; commons `SwapExactInQuote` still has only `amount_out`, `fee`, `protocol_fee` (`quote.rs:8-12`) |
| P2.7 | Raydium pins are comments, not Cargo git deps | **Still true** | `lib.rs:10-11` |

### Other previous claims

| Claim | Result on `03c5fb9` |
| --- | --- |
| origin/main = `9e7238b` | **Refuted.** Current origin/main is `03c5fb9` |
| `ProtocolQuote` exists; `QuoteRequest` does not; API is `quote_exact_in` | Confirmed |
| DLMM commons pin `1532e540…` | Confirmed |
| klend-interface pin `c3258aaa…` | Confirmed |
| Catalog: exact-out absent | Confirmed |
| Catalog: `evaluate_loop` does not subtract pool fees twice | Confirmed |
| Catalog: unknown impact rejected, not treated as zero | Confirmed (`risk.rs:445-469`) |
| DAMM TLV `unwrap_or_default` fail-open | **Still refuted** (`lib.rs:259`) |
| Orca/Pump/wide/segments are dirty extras vs origin/main | **Refuted vs current main.** Those paths are committed on `03c5fb9`. They remain untracked vs local HEAD `ac23ca3`. `clmm_dlmm.rs` and `marginal_stepper.rs` remain dirty-only. |

## 6. Findings by severity on current main

### P1

1. **Fee fields cannot represent unknown.** `ProtocolQuote` still uses `u64`. Evidence: `arb-protocol-interface/src/lib.rs:53-71`.
2. **Canary runbook vs `Config::default` contradiction.** Evidence: `docs/runbooks/canary-mainnet.md:3-6` vs `crates/arb-config/src/lib.rs:697-709`. Same stale claim in `docs/knowledge/protocols/meteora-dlmm/IMPLEMENTATION_GAP_ANALYSIS.md:28`.
3. **DAMM v2 has no upstream commit pin.** Evidence: `crates/arb-damm-v2/Cargo.toml`; comments in `lib.rs:5`.

The previous CPMM/DAMM “always `price_impact_bps: None`” P1 is **not** restated as P1. Admission still fail-closes on `None` (`risk.rs:467-468`), so a future adapter that omits impact remains blocked.

### P2

1. `QuoteProvenance.provider` is always `"snapshot-view"` (`arb-types/src/lib.rs:340`).
2. Account digests are FNV-1a 64, not cryptographic hashes.
3. Plan fields still missing from `ProtocolQuote` except the newly added `spot_price_x64`.
4. DAMM/DLMM/CLMM store `creator_fee: 0`.
5. Raydium `transfer_fee` maps `get_extension` error to `Ok(0)` (`lib.rs:320-321`).
6. DLMM `end_bin` stays `None` (`lib.rs:2067-2070`).
7. Raydium pins remain comments.
8. CPMM impact uses gross `amount_in` and net `amount_out` against vault reserves (`cpmm.rs:577-588`, `:863-864`). Token-2022 fees can distort that diagnostic. Not an `amount_out` bug.
9. DLMM mint gate allows `DefaultAccountState` through when `get_extension` fails (`lib.rs:584-592` uses `if let Ok`). Corrupt extension bytes can skip the frozen-state reject.

### Documentation / operational

- `docs/18-solana-info-knowledge-implementation-plan.md:6` still locks `9e7238b`.
- Dysnix crate lists omit Orca/Pump (`SOLANA_HFT_ARCHITECTURE.md:11`).
- DLMM KB line numbers are stale vs current adapter (`IMPLEMENTATION_GAP_ANALYSIS.md:16` cites `lib.rs` 1006-1016; quote is now `:1903`. `05-token-2022.md:24` cites `:1077-1087`; transfer-fee mapping is now `:2025-2035`. `05-token-2022.md:71` cites swap2 remaining accounts `:1227-1232`; now `:2181`).
- Raydium README on `03c5fb9` (`docs/knowledge/protocols/raydium/README.md:28-34`) says builders lift a net floor to gross and names `min_gross_out_covering_net`. Current builders keep net receipt units (`cpmm.rs:1039-1045`, `clmm.rs:1394-1400`). `min_gross_out_covering_net` was not found in `crates/arb-raydium` on this SHA. Code comments say cp-swap / CLMM `swap_v2` compare net output-account delta. This pass did not re-read the pinned Raydium program sources to settle gross vs net. Treat as a documentation/code conflict, not a proven on-chain bug.
- Catalog `HFT-FUNCTION-CATALOG.md:78` still says Raydium slippage checks `amount_out_gross`. Same unresolved conflict.

## 7. Step 2 — DLMM parity audit (report only)

Authority: pinned `commons` `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1`. Adapter on `03c5fb9`: `crates/arb-meteora-dlmm/src/lib.rs`. This is quote/SDK parity evidence, **not** on-chain program-binary parity.

### 7.1 Trace

1. **Decode.** `decode_lb_pair` `:325-338` checks owner, discriminator, `pod_read_unaligned_skip_disc`, `validate_collect_fee_mode` `:112-118`, `validate_pair_pdas` `:129-151`. Bin array / bitmap decode `:342-369`. Unknown collect-fee mode rejects instead of commons’ input-fee fallback.
2. **Load.** `load_quote_state_with_take` `:647-752` requires pool, optional bitmap, bin arrays, mints, reserves, oracle. Missing bin array rejects via `view.require`. Bitmap PDA mismatch rejects. Bin-array PDA/index mismatch rejects.
3. **Mint gate.** `mint_account_from_snapshot` `:548-623` fail-closes on unpack/TLV errors, active hooks, frozen default state (when decode succeeds), and unsupported extensions. Token-2022 transfer fee itself is left to commons.
4. **Preconditions.** `validate_quote_preconditions` `:62+` rejects disabled / unactivated pairs before the walk. Tests cover clock-behind-pair reject.
5. **Quote.** `quote_exact_in` `:1903-2075` calls `commons::quote_exact_in` (`:1969-1978`). Adapter does not reimplement the bin walk for `amount_out`. Retry expands bin-array take on liquidity/missing-array errors. Missing bitmap extension maps to `MissingAccount`.
6. **Commons math (pinned checkout).** `quote.rs:543-649`: activation check, `update_references`, input transfer-fee exclude, bin-array walk, per-bin volatility update, output transfer-fee exclude. `SwapExactInQuote` returns net `amount_out`, gross `fee`, `protocol_fee`.
7. **Transfer-fee ledger fields.** Adapter recomputes `input_transfer_fee` with `calculate_transfer_fee_excluded_amount` and `output_transfer_fee` with `calculate_transfer_fee_included_amount` on already-net `quote.amount_out` (`:2025-2035`). Matches KB `05-token-2022.md` intent; KB line numbers are stale.
8. **Fee split.** `non_protocol_fee` `:1054-1059` stores `fee - protocol_fee`. `protocol_fee > fee` rejects.
9. **Accounts / provenance.** `required_account_list` `:755-772`. Provenance digests from `view.require`.
10. **Swap build.** `build_swap_instruction` `:2077-2201` rejects digest drift, rebuilds state, chooses `Swap` vs `Swap2` from token programs, sets `host_fee_in` to program id, appends `quote.traversed_aux_accounts` as remaining bin arrays. `min_amount_out` is written through unchanged (`:2180-2188`).

### 7.2 What matches pinned commons

- `amount_out` / gross fee / protocol fee path is delegated to commons. Fixture `golden_quote_matches_pinned_commons_without_host_or_composition_deduction` (`tests/fixtures.rs:1927`) calls `commons::quote_exact_in` directly. Worktree test passed.
- Two-bin fee path `adapter_quote_matches_independent_sdk_math_with_fees_across_bins` (`:1313`) passed.
- PDA tests `pda::tests::matches_pinned_commons_sdk_for_account_pdas` passed.
- Token-2022 transfer-fee fixture tests passed.
- No `f32`/`f64` in `arb-meteora-dlmm` on this SHA.

### 7.3 Remaining DLMM gaps (not rewritten)

| ID | Severity | Finding | Evidence |
| --- | --- | --- | --- |
| D1 | High residual | On-chain `lb_clmm` bytecode vs commons `1532e54` is still unverified. Quote tests ≠ `simulateTransaction` / program dump. | KB README; `OPEN_QUESTIONS.md` #1; `ON_CHAIN_VALIDATION.md` |
| D2 | Medium | `end_bin` always `None` because commons quote struct has no ending bin. | adapter `:2067-2070`; commons `quote.rs:8-12` |
| D3 | Medium | Instruction remaining accounts come from adapter `traversed_bin_array_keys_for_input` (`:832-950`), a fee-aware depth walk, not from commons’ internal walk. Quote `amount_out` still comes from commons. If the hint walk under-counts arrays, the built swap can miss a remaining account. This pass did not prove remaining-account equality with commons or with a landed transaction. | `:1954-1960`, `:2111-2119`, `:2192-2194` |
| D4 | Low | Depth / traversed hints ignore Token-2022 transfer fees (`bin_rate_and_input` comment `:1109-1110`). Admission remains `quote_exact_in`. | `:1105-1135` |
| D5 | Low | `host_fee_in` is the program-id placeholder. Host fee unmodeled. | `:2147`, `:2167`; `OPEN_QUESTIONS.md` #10 |
| D6 | Low | `swap2` remaining-account slices stay empty; active hooks reject. | `:2181`; mint gate `:594-606` |
| D7 | P2 | `DefaultAccountState` decode failure is ignored (`if let Ok`). | `:584-592` |
| D8 | Doc | KB / gap analysis line numbers and live-submit default sentence are stale vs `03c5fb9`. | §6 documentation |
| D9 | Open | Reward update during swap, composition fee, invalid `fee_on_input` byte on-chain, DLMM Pro pool in universe. | `OPEN_QUESTIONS.md` #3, #4, #5, #7 |

**Do not claim on-chain parity.** Worktree tests prove adapter quotes match pinned commons on fixtures, including Token-2022 cases. They do not prove the deployed program.

### 7.4 OPEN_QUESTIONS remaining after this pass

All ten items in `docs/knowledge/protocols/meteora-dlmm/OPEN_QUESTIONS.md` remain open or residual as written. This pass did not run `run_commons_swap_integration.ps1`, did not dump mainnet bytecode, and did not simulate a live swap. Item 2 quote vectors exist; simulation residual remains.

## 8. Commands run and actual results

Inspection:

- `git fetch origin`; `git rev-parse HEAD` / `origin/main`; solana-info `git rev-parse HEAD`
- `git log 9e7238b..origin/main`
- `git show 03c5fb9:…` and worktree reads
- `git worktree add --detach %TEMP%\solana-hft-audit-03c5fb9 03c5fb94cd74e3abd3eda443920eb7e8657eba98`

Worktree HEAD = `03c5fb94cd74e3abd3eda443920eb7e8657eba98`. Dirty checkout HEAD remained `ac23ca3`.

A first `cargo fmt --all -- --check` invocation reported exit 0, but the shell cwd after that call was the dirty repo, so that run is **not** used as evidence. The verified fmt/test runs below were executed after `Set-Location` to the worktree and `git rev-parse HEAD` = `03c5fb9`.

| Command | Tree | Result |
| --- | --- | --- |
| `cargo fmt --all -- --check` | clean worktree `03c5fb9` | exit 0 |
| `cargo test -p arb-math --locked --offline` | clean worktree | 24 unit (incl. `wide`) + 4 `fixed_semantics` + 4 `u256_oracle` = **32 passed** |
| `cargo test -p arb-protocol-interface --locked --offline` | clean worktree | **8 passed** (was 7 on `9e7238b`) |
| `cargo test -p arb-types --locked --offline` | clean worktree | **5 passed** |
| `cargo test -p arb-strategy --test composition --locked --offline` | clean worktree | **32 passed** |
| `cargo test -p arb-meteora-dlmm --locked --offline` | clean worktree | 11 lib + 47 fixtures + 1 live_slot + 1 sdk_historical = **60 passed** |

Not run: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, dirty-tree tests, Raydium/DAMM/Kamino crate tests, DLMM BPF integration script, live submit, Devnet land, mainnet.

Dirty-tree tests were **not** used as baseline evidence.

## 9. Files written

- `docs/audit/KNOWLEDGE_DRIVEN_LATEST_MAIN.md` (this report, new file)
- `C:\Users\azoozz\.cursor\skills\solana-hft-knowledge-parity\SKILL.md` (locked scope updated: current origin/main re-lock + Step 2 DLMM report)

No adapter, strategy, config, canary runbook, `MAIN_KNOWLEDGE_GAP_REPORT.md`, or `KNOWLEDGE_DRIVEN_STEP0_STEP1.md` was edited. No commit. No PR.

## 10. What was not done

- No DLMM/DAMM/Raydium/Kamino/Orca/Pump math rewrite.
- No documentation correction of stale KB line numbers, canary runbook, Raydium min-out prose, or `docs/18` baseline SHA.
- No on-chain program-binary parity (`ON_CHAIN_VALIDATION.md`).
- No DAMM v2 upstream pin selection.
- No remaining-account differential between DLMM instruction builder and commons/on-chain swap.
- No Raydium pinned-program re-read to settle min-out gross vs net.
- No workspace clippy/test.
- No inspection of dirty-tree adapter diffs as baseline.
- Did not read `.env`.
- Did not use untracked `main-knowledge/` as authority.
- Did not update dirty local files that changed concurrently during this pass.

## 11. Recommended next slice

**Next slice:** documentation-only repair of stale claims on current main, then a DAMM v2 pin + remaining-account / min-out settlement pass. Still no live trading.

Priority order:

1. Correct stale docs that contradict code: canary runbook vs `Config::default`, DLMM gap-analysis live-submit sentence, Raydium README min-out lift claim, DLMM KB line numbers, `docs/18` baseline SHA, dysnix crate lists.
2. Pin DAMM v2 to a named upstream revision before any DAMM math rewrite.
3. DLMM remaining-account parity: prove `traversed_aux_accounts` covers every bin array commons/on-chain swap needs.
4. Keep on-chain DLMM validation open until BPF/`simulateTransaction` evidence exists.
5. Shared contract P1s that remain: unknown-fee representation, DAMM pin, canary/default contradiction.

Dirty tree still contains overlapping uncommitted adapter/strategy work. Any later code slice must keep using `git show 03c5fb9:path` or a clean worktree, and must not mix dirty files into the baseline.
