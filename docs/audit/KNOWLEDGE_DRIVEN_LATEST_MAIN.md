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

## 12. P0 verification matrix — 2026-12-27

Evidence-verified recheck of the P0 claim list (2026-12-27). Verdicts below are
the evidence-pass conclusions; "Already fixed" means the claimed defect was
not reproduced in the current tree — it does **not** by itself prove on-chain
parity. This docs-only append did not re-run cargo; the verification counts
in §12.2 are recorded as reported by the 2026-12-27 evidence pass.

### 12.1 Claim verdicts

| Claim | Verdict | Key evidence (file:line) |
| --- | --- | --- |
| Kamino kLend accounts / sysvar / u8 index / sentinel / round-half | **Already fixed** (pinned `c3258aa`; report's ceil claim refuted) | `Cargo.lock:3492` (`klend?rev=c3258aaab68c1820fb0e34cab33d0d5e09ebf118`); `crates/arb-kamino-klend/src/lib.rs:187-188` (round-half-away-from-zero) |
| Pump `i128` negative `virtual_quote_reserves` | **False conflation** — `arb-pump` is the bonding-curve program (`6EF8…`), `virtual_quote_reserves: u64` at offset 16; PumpSwap `pAMMBay…` is a different program, not implemented here | `crates/arb-pump/src/lib.rs:33`, `:110`, `:176-183` (verified-live note), `:203` (`read_u64(&snap.data, 16)`) |
| Raydium Stable post-2026-06-22 layout | **Already fixed** | `crates/arb-raydium-stable/src/lib.rs:25`, `:961`, `:1262` (9-account post-2026-06-22 layout) |
| Raydium AMM v4 `swap_base_in_v2` | **Already fixed** | `crates/arb-raydium-amm-v4/src/lib.rs:15`, `:21-23`, `:60`, `:656` |
| CPMM creator-fee semantics | **Matches docs mirror; Unverified parity** — pinned `raydium-cp-swap` source absent from repo | `crates/arb-raydium/src/cpmm.rs:101-102` (`creator_fee_on`, `enable_creator_fee`); no git pin (see §3.3) |
| Solana v1/v0 budget + RPC `V1` read + `v1_priority` | **Already fixed** | `crates/arb-executor/src/tx_budget.rs:3`, `:38-41`, `:365` (`for_v1_simd0385`) |
| Token-2022 double fee | **Real on-chain cost, correctly netted** — not a profit double-subtraction | `crates/arb-meteora-dlmm/src/lib.rs:1063` (T22 fee applied in exact quote, rejected in analytical sizing) |
| DLMM negative bins / `swap2` / volatility | **Already fixed** | `crates/arb-meteora-dlmm/src/lib.rs:13`, `:59`, `:1032`, `:1260` |
| DLMM Pro tick indexing | **Already fixed** in code; PDA endianness separately **Unverified** (see `OPEN_QUESTIONS.md` #13) | `crates/arb-meteora-dlmm-pro/src/lib.rs:1541-1562`, `:1750-1755` |
| DAMM v2 fee modes + caps | **Already fixed** | `crates/arb-damm-v2/src/lib.rs:1190` (RateLimiter mode gate; see also §12.1.1) |
| DAMM v1 unlocked vault | **Already fixed** | `crates/arb-meteora-damm-v1/src/lib.rs` (vault-lock gate; no line pinned in this pass) |

### 12.1.1 Confirmed gaps fixed this round

| # | Fix | Files |
| --- | --- | --- |
| 1 | `arb-pump` Token-2022 `TransferFeeConfig` netting, fail-closed on malformed/unknown mint TLV | `crates/arb-pump/src/lib.rs:13`, `:18`, `:42-47`, `:445-448` |
| 2 | `tx_budget` private fields + re-validation on gated conversions + `#[cfg(test)]`-only dead production APIs | `crates/arb-executor/src/tx_budget.rs:200-220`, `:248` (`validate_fields`), `:50` |
| 3 | DAMM v2 builder rejects RateLimiter pools (legacy `swap` carries no remaining accounts; `swap2` support deferred) | `crates/arb-damm-v2/src/lib.rs:1183-1195` (gate at `:1190`; test `:1624`) |
| 4 | Shared `MAX_KAMINO_PRICE_AGE_SECS = 300` dedup + pricing single-flight TOCTOU fix | `apps/bot/src/scanner/scan_multi/mod.rs:69-74`, `kamino.rs:228-255`, `pricing.rs:1277-1294` |
| 5 | `arb-state` dead sibling helpers removed | `crates/arb-state/src/lib.rs` |

### 12.2 Verification results (as reported 2026-12-27)

| Check | Result |
| --- | --- |
| `cargo test --workspace` | **1243 passed / 0 failed / 2 ignored** |
| `cargo fmt --all -- --check` | **clean** |
| `cargo clippy --workspace --all-targets -- -D warnings` (verbatim) | **fails (pre-existing)** — `arb-types` `missing_docs` (88), local `cfg_attr(not(ci))` |
| `cargo clippy --cfg ci …` | **passes** (with `ci` cfg the local `missing_docs` lint is not applied) |

Both clippy outcomes are recorded as-is: the verbatim failure is a
pre-existing local-cfg lint artifact, not introduced by this round, and the
`--cfg ci` pass does not erase the verbatim result.

### 12.3 Open items

1. **Operator confirmation:** Kamino price-age ceiling 300s (current
   `MAX_KAMINO_PRICE_AGE_SECS`) vs 120s — needs an operator decision.
2. **Vendoring:** Pump IDL and pinned `raydium-cp-swap` source are absent;
   CPMM creator-fee parity stays Unverified until vendored.
3. **DLMM Pro PDA endianness:** `i32` LE tick-array seed unverified vs
   upstream — tracked as `OPEN_QUESTIONS.md` #13 in the DLMM KB.
4. **Transfer hooks:** active transfer-hook support deferred (fail-closed
   reject), consistent with §7.3 D6.

## 13. Round 2 (P1+P2 + shadow prep) — 2026-12-27

Round-2 record (P1+P2 fixes plus shadow-deployment preparation), appended
2026-12-27 in the §12 style. Counts in §13.2 are recorded verbatim as
reported by the round-2 verification pass; this docs-only append did not
re-run cargo. "VERIFIED" below means verified against the named pinned
source/IDL, not on-chain program-binary parity unless stated.

### 13.1 Changes recorded

| # | Item | Outcome | Key evidence (file:line) |
| --- | --- | --- | --- |
| 1 | Kamino price-age ceiling | Reverted 300s → **120s** shared const; stale-uplift tier restored at **60s**, reachable band effectively **61–119s** (strict freshness `<` excludes 120) | `apps/bot/src/scanner/scan_multi/mod.rs:74` (`MAX_KAMINO_PRICE_AGE_SECS = 120`); `apps/bot/src/scanner/scan_multi/pricing.rs:1234` (`STALE_UPLIFT_THRESHOLD_SECS = 60`), `:1247` (`age > threshold`) |
| 2 | CPMM upstream parity | **VERIFIED** vs `raydium-cp-swap@3d691227`: quote math agrees line-by-line; one amount-neutral boolean nuance when creator fees are disabled. `creator_fee_on` mapping test added | `docs/knowledge/protocols/raydium/CPMM_UPSTREAM_PARITY.md`; `crates/arb-raydium/src/cpmm.rs:101-102` |
| 3 | Pump IDL parity | **VERIFIED** vs `pump-fun/pump-public-docs@e244b35` snapshot (SHA-256 `a6c28543705f154d55215f6b12ecebdd1208bde6b68ea3b0dd30021b522a09c7`): buy 16 / sell 14 account orders + discriminators agree; ordered-vector test added | `docs/knowledge/protocols/pump/README.md:5-17`, `:24-46` (buy), `:53-70` (sell) |
| 4 | DLMM Pro tick-array PDA | LE seed **VERIFIED** vs `dlmm-pro-sdk@908b1d8` commons `pda.rs`; `OPEN_QUESTIONS.md` #13 closed; pinning test added | `docs/knowledge/protocols/meteora-dlmm/OPEN_QUESTIONS.md:77`, `:87-88`, `:98` |
| 5 | DLMM classic TransferHook plumbing | Fail-closed plumbing implemented (`ExtraAccountMetaList` under hook-program PDA, slices X/Y before bin arrays, `u8::try_from` lengths); **live-mint parity UNVERIFIED**, risks documented | `crates/arb-meteora-dlmm/src/lib.rs:14`, `:48-88`, `:194`, `:1014-1028` |
| 6 | DAMM v2 builder | Migrated legacy `swap` → **`swap2`** (25 bytes, discriminator from in-repo IDL `meteora-damm-v2-idl.json`, 14 accounts unchanged); RateLimiter still fail-closed reject. `SwapMode 0 = ExactIn` not enumerated in IDL — confirm by simulation before live use | `crates/arb-damm-v2/src/lib.rs:57-82`, `:1193-1205`, `:1234`, `:1695-1716` |
| 7 | U256 partial dedup | `arb-math` `wide.rs` is **U512, not U256**; canonical U256 (`arb-math/src/lib.rs`) lacks inherent ops (orphan rule), so add/sub/mul/isqrt delegated while Knuth division/shifts stay local, divergences documented in module headers. Raydium `checked_mul_u128` `hi != 0` rejection divergence preserved | `crates/arb-math/src/lib.rs:201` (`pub struct U256`); `crates/arb-math/src/wide.rs:11` (`pub struct U512`) |
| 8 | God-file splits | Pure moves, test counts preserved: `arb-strategy` `graph.rs` 4594 lines → facade + 7 submodules (19 tests); `arb-executor` `engine.rs` 3437 → facade 273 + 6 submodules (21 tests, cargo check passed); `scan_multi` `run.rs` 4899 → `run/mod.rs` + 7 submodules (35 tests). `run/entry.rs` 3256-line `run()` monolith remains — needs behavior-preserving extraction later | `crates/arb-strategy/src/graph/` (7 files); `apps/bot/src/scanner/scan_multi/run/entry.rs` |
| 9 | Telegram extraction | Extracted to `apps/notifier` crate (bounded 256 channel `try_send`, detached worker, JSON-lines sidecar bin); bot shims ~10 lines; env vars/message bytes unchanged. True process separation is future work; dashboard poller still in-process | `apps/notifier/src/lib.rs`, `notifier.rs`, `main.rs`, `format.rs`, `reporter.rs` |
| 10 | Build / ops | Release profile `lto=fat` / `codegen-units=1` / opt3, panic kept `unwind` (metrics-server `catch_unwind` reason), multi-stage `Dockerfile`, `.dockerignore` excludes `Solana-DeFi-Knowledge`; `docs/ops/SHADOW_DEPLOYMENT.md` created with honest findings (no Yellowstone/ShredStream env wired in `apps/bot`, landing gates unmeasurable in pure shadow, no frontend/Vercel source in repo, daily-loss cap default `UNLIMITED_CAP`, all deployment steps APPROVAL-GATED) | `Cargo.toml`; `Dockerfile`; `.dockerignore`; `docs/ops/SHADOW_DEPLOYMENT.md` |

### 13.2 Verification results (verbatim, round 2)

| Check | Result |
| --- | --- |
| `cargo test --workspace` | **1253 passed / 0 failed / 2 ignored** (70 suites) |
| Targeted: `arb-pump` | **13 passed** |
| Targeted: `arb-raydium` | **92 passed** |
| Targeted: `arb-damm-v2` | **76 passed** |
| Targeted: `arb-meteora-dlmm` | **73 passed** |
| Targeted: `arb-meteora-dlmm-pro` | **16 passed** |
| Targeted: `arb-strategy` | **246 passed / 1 ignored** |
| Targeted: `arb-executor` | **86 passed / 1 ignored** |
| Targeted: notifier | **11 passed** |
| Targeted: bot `scanner::` | **174 passed** |
| `cargo fmt --all -- --check` | **clean** |
| `cargo clippy --workspace --all-targets -- -D warnings` (verbatim) | **fails (pre-existing)** — `arb-types` `missing_docs` 88, local `not(ci)` cfg |
| `cargo clippy --cfg ci …` | **passes** (same local-cfg artifact as §12.2) |

Honest mid-round note: DLMM compile breakage (E0769/E0407/E0599) occurred
during round 2 and was fixed mechanically by the verification worker
(`HookSeed` tuple variant + inherent impl move) before the counts above.
The breakage and its fix are recorded here rather than omitted.

### 13.3 Still open

1. **Live-mint TransferHook parity** for DLMM classic (item 5) — UNVERIFIED.
2. **DAMM v2 `SwapMode`** simulation confirmation (item 6) before live use.
3. **U256 full migration** round (item 7) — division/shifts still local.
4. **`run/entry.rs` monolith extraction** (item 8) — behavior-preserving
   refactor still owed.
5. **Runbook approval gates** in `docs/ops/SHADOW_DEPLOYMENT.md` remain
   APPROVAL-GATED; no deployment step was executed.
6. **Verbatim clippy** `arb-types` `missing_docs` (88) — pre-existing, local
   `not(ci)` cfg only.
7. **Commit not yet made** — dirty tree preserved; this append is docs-only.

## 14. Round 3 — zero warnings, debug sweep, borrow/profit measurement — 2026-12-27

Round-3 record (zero-warnings closure, debug sweep, and borrow/profit
measurement), appended 2026-12-27 in the §12/§13 style. Counts and headlines
in §14.1–§14.3 are recorded verbatim as reported by the round-3 verification
pass; this docs-only append did not re-run cargo. The earlier rounds'
verbatim clippy failure (`arb-types` `missing_docs` 88, §12.2 / §13.2) is
now closed (see §14.1).

### 14.1 Zero warnings achieved

All 1,209+88 `missing_docs` across 20 crates documented with semantic `///`
docs (no `#[allow]` additions, `cfg_attr` untouched).

| Check | Result |
| --- | --- |
| `cargo clippy --workspace --all-targets -- -D warnings` (verbatim, `RUSTFLAGS` unset, no `--cfg ci`) | **exit 0, first run** |
| `cargo fmt --all -- --check` | **exit 0** |
| `cargo check --workspace --all-targets` | **zero warning lines** |
| `cargo test --workspace` | **1254 passed / 0 failed / 2 ignored** (ignored = `bench_shadow_run_once` + `oracle_5000_scenarios` opt-in suites) |

### 14.2 Debug sweep

**0 CRITICAL/HIGH confirmed;** production `unwrap`/`expect`/`panic` = **0**
workspace-wide (grep-classified, test code excluded).

| # | Item | Outcome | Key evidence (file) |
| --- | --- | --- | --- |
| 1 | `pending.rs` `as`-`i64` wrapping casts | **LOW fix:** saturating `saturating_i64_from_i128` helper + regression test `saturating_deviation_clamps_instead_of_wrapping` | `apps/bot/src/pending.rs` |
| 2 | Notifier spawn/retry + poller/legacy send failures swallowed with `let _ =` | **LOW fix:** now `warn!`-logged instead of `let _ =` | `apps/notifier/` |
| 3 | `dead_pool_skipped_reevals` counter not surfaced | **LOW fix:** counter wired into shutdown report | `apps/bot/src/scanner/scan_multi/run/entry.rs` |

Hypotheses **NOT** fixed (design decisions, recorded not actioned):

| # | Hypothesis | Why not fixed |
| --- | --- | --- |
| H1 | Mint-as-static classification in `scan_multi/snapshot.rs` (82-byte token account restamped, supply/authority mutable on classic mints) | Design decision |
| H2 | Duplicated notifier env parsing | Design decision |
| H3 | `render_view` poisoned-lock swallow | Design decision |
| H4 | `get_array_start_index` `pub fn` `tick_spacing == 0` panic (unreachable internal) | Design decision |

### 14.3 Borrow/profit measurement

Full record: `docs/audit/PROFIT_MEASUREMENT_2026-12-27.md`. **NOT a live
profit claim.** Headlines verbatim:

| Track | Headline |
| --- | --- |
| Track A (live-readonly shadow simulate pass) | 172 pools / 306 reserves truncated 1-page, 207 candidate routes, 0 positive, best `net_profit_raw = -6`, simulation skipped entries; drain timeout prevented self-termination, worker stopped only its own exe |
| Track B (Kamino fee 0.05% fixture) | 75,000 raw per SOL-equiv ($150), borrow 1 raw rejected `BorrowTooSmall` |
| CPMM→CPMM 1e6 reserves | No net-positive scenario; +5% skew optimal gross borrow 10,759 raw, gross +240 vs priority 50,000 ⇒ NET_jito -50,760 / NET_direct -49,760; break-even skew ~55bps (T22 0%) vs ~1,142bps (5% double T22); at 1000x reserves +5% NET_jito +118,239 |

### 14.4 Still open

1. **Hypotheses above** (§14.2 H1–H4) — design decisions, not fixed.
2. **Live-mint TransferHook parity** for DLMM classic — UNVERIFIED (§13.3 item 1).
3. **DAMM v2 `SwapMode`** simulation confirmation before live use (§13.3 item 2).
4. **U256 full migration** round (§13.3 item 3) — division/shifts still local.
5. **`run/entry.rs` monolith extraction** (§13.3 item 4) — behavior-preserving
   refactor still owed.
6. **Notifier true process separation** — still in-process (§13.1 item 9).
7. **Commit pending** — dirty tree preserved; this append is docs-only, no commit.

## 15. Round 4 — Kamino fee correction, fail-closed screening, deep pools, exhaustive pagination — 2026-12-27

Round-4 record (Kamino live-fee fail-closed correction, absent-reserve
fail-closed screening, deep-pool defaults, and exhaustive-by-default
pagination), appended 2026-12-27 in the §12/§13/§14 style. Numbers below are
verbatim as verified this session. This docs-only append did not re-run cargo
or the live run described in §15.6.

### 15.1 Kamino fee correction

Code is now fail-closed on the live per-reserve `flash_loan_fee_sf`:
`max(live, floor)` only raises the fee; sentinel `u64::MAX` and values
`>100%` reject; `live_flash_fee_sf` helper lives in
`apps/bot/src/scanner/scan_multi/kamino.rs`;
`calculate_origination_fee` self-checks the live field (rejects sentinel
rather than treating it as a fee).

| Item | Outcome | Key evidence (file:line) |
| --- | --- | --- |
| Default floor | `DEFAULT_MIN_FLASH_LOAN_FEE_SF` changed `11_529_215_046_069` (0.001%) → `0` | `crates/arb-config/src/lib.rs:35` |
| `.env.example` | commented opt-in only (no active floor shipped) | `.env.example` |
| Scanner comment | floor comment updated to match the `0` default | `apps/bot/src/scanner/scan_multi/mod.rs` (comment) |
| Docs | flash-loan fee section updated | `docs/FLASH_LOAN_EXECUTION.md:42-49` |

**Operator warning:** a real `.env` explicitly setting
`MIN_FLASH_LOAN_FEE_SF=11529215046069` keeps the old floor by opt-in — the
code default no longer supplies it. Verified this session: the real `.env`
does **NOT** set `SCAN_MIN_POOL_TVL_USD` / `SCAN_MIN_VOLUME_24H_USD`.
`MIN_FLASH_LOAN_FEE_SF` presence in the real `.env` was **not checked** in
this round and remains an open operator check (§15.7).

### 15.2 Absent-reserve fail-closed screening

| # | Site | Defect → fix | Evidence |
| --- | --- | --- | --- |
| 1 | `spot_filter.rs` | absent Kamino fee previously mapped to `Pass` at fee `0`; now absent fee → `Unknown` (not `Pass@0`). Present-zero fee path unchanged. Regression test added | `apps/bot/src/scanner/scan_multi/spot_filter.rs` |
| 2 | `candidates.rs` | known-reserve tier now evaluated before depth tier. The fee lookup was already `unwrap_or(u64::MAX)`; the defect was ordering (depth-first let unknown-reserve routes rank ahead). Regression test added | `apps/bot/src/scanner/scan_multi/candidates.rs` |

### 15.3 Deep pools

| Item | Change | Evidence |
| --- | --- | --- |
| TVL floor | `min_tvl_usd` **$2,000 → $50,000** | `apps/bot/src/universe.rs` (`PoolScanFilters`); env `SCAN_MIN_POOL_TVL_USD` preserved; `0` disables |
| Volume floor | `min_volume_24h_usd` **$500 → $5,000** | `apps/bot/src/universe.rs`; env `SCAN_MIN_VOLUME_24H_USD` preserved; `0` disables |
| Missing TVL | fails closed when the floor is `> 0` (unknown TVL does not pass a positive floor) | `apps/bot/src/universe.rs` |
| Ranking | depth-only: `depth_rank` / `route_depth_key`, unknown depth last | `apps/bot/src/scanner/scan_multi/candidates.rs` |
| Spot depth | `depth_xy` / `depth_yx` derived from `absorbable_input` | `apps/bot/src/scanner/scan_multi/spot_filter.rs` |
| Script alignment | scan script params aligned to the new defaults and propagated to the bot child env | `apps/bot/scripts/scan_multi.ps1` (~757-759) |
| `.env.example` | new keys documented | `.env.example:296-297` |

**Tradeoff (recorded, not hidden):** fewer routes survive the deep floors;
Pump / small pools are excluded unless the operator lowers the env values
(`0` disables a floor).

### 15.4 Exhaustive pagination

| Item | Outcome | Evidence |
| --- | --- | --- |
| Silent cap removed | `MAX_GPA_V2_PAGES=400` removed from discovery; no silent truncation | `apps/bot/src/scanner/scan_multi/discovery.rs` |
| Cap semantics | `DISCOVERY_MAX_PAGES` unset / `0` / invalid = unlimited cursor walk; a positive cap is allowed but sets `pagination_complete=false` loudly (never silent) | `apps/bot/src/scanner/scan_multi/discovery.rs` |
| Walk safety | dedupe by pubkey; empty / repeated / no-progress page fails closed; 120ms pacing between pages | `apps/bot/src/scanner/scan_multi/discovery.rs` |
| Tests | 7 new pagination tests | `apps/bot/src/scanner/scan_multi/discovery.rs` (tests) |
| Script gaps fixed | `$MaxPages` default already `0`; probe now walks past reported totals, dedupes, fails loud mid-pagination, and hands `DISCOVERY_MAX_PAGES` off via env | `apps/bot/scripts/scan_multi.ps1` |
| Pump in-bot discovery (new) | visibility-only `arb-pump` API; mint resolved via owner-memcmp token GPA + dual PDA check (`curve_pda` + ATA); ambiguity fails closed; 7 tests. Scale risk noted: ~1M curves | `crates/arb-pump` (visibility API); `apps/bot/src/scanner/scan_multi/discovery.rs` |

### 15.5 Final gate (verbatim)

| Check | Result |
| --- | --- |
| `cargo fmt --all -- --check` | **exit 0** |
| `cargo clippy --workspace --all-targets -- -D warnings` (`RUSTFLAGS` unset) | **exit 0** |
| `cargo test --workspace` | **1288 passed / 0 failed / 2 ignored / 70 suites** |
| Warning count | **0** |

Bot clippy errors fixed to reach the gate (2): `RecordedCursors` alias in
`apps/bot/src/scanner/scan_multi/discovery.rs`, and cast removal at
`apps/bot/src/scanner/scan_multi/kamino.rs:435`.

This closes the verbatim clippy failure recorded in §12.2 / §13.2
(`arb-types` `missing_docs` 88) and supersedes the §14.1 zero-warnings
result (1254 passed) with the round-4 counts above (1288 passed).

### 15.6 Live shadow run evidence

Safety posture for the run: `APP_MODE=shadow`,
`ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, cluster
`mainnet-beta`; script defaults `MaxPages=0` / TVL `50000` / Vol `5000`
matching §15.3/§15.4.

Completed exhaustive walks (verbatim):

| Venue | Pages | Unique pools | Duplicates | Complete |
| --- | --- | --- | --- | --- |
| Meteora DLMM | 279/279 | 100,134 | 39,340 dup | `True` |
| Meteora DAMM v2 | 330/330 | 125,488 | 39,199 dup | `True` |
| Meteora DLMM-Pro | 8 pages | 3,562 | — | `True` |
| Meteora DAMM v1 | 432 pages | 79,149 | — | `True` |

Raydium walk did **not** complete: at ~48min it was at page 1,034+ with
`hasNextPage` still true (~200k rows), and the volume sort had not started.
The worker stopped **ONLY its own PID 24380**. Consequently Kamino / Pump /
bot routes were **NOT** reached in this run, and after-deep-filter totals
were **not observed**.

The prior inventory artifact (`pools=172`, `reserves=306`,
`complete=False`, cf. §14.3 Track A) is from an earlier run, **not** this
round-4 run; it must not be quoted as round-4 evidence.

**Operational conclusion:** exhaustive-by-default is operationally `>1h` on
Raydium alone. Operator decision needed: accept the `>1h` Raydium walk, or
run with a `-MaxPages` cap (loud `pagination_complete=false`, §15.4).

### 15.7 Not done / still open

1. **Live Kamino fee observation** on a completed run — not observed (§15.6
   stopped before Kamino); operator check for real-`.env`
   `MIN_FLASH_LOAN_FEE_SF` presence also not done (§15.1).
2. **Pump count** — in-bot Pump discovery added (§15.4) but the round-4 run
   never reached Pump; count not observed.
3. **Candidate routes / positives after deep filters** — not observed; the
   run stopped in the Raydium walk before route construction (§15.6).
4. **TransferHook live-mint parity** for DLMM classic — still UNVERIFIED
   (§13.3 item 1, §14.4 item 2).
5. **DAMM v2 `SwapMode=0` simulation confirmation** — still owed before
   live use (§13.3 item 2, §14.4 item 3).
6. **U256 full migration** — still owed (§13.3 item 3, §14.4 item 4).
7. **`entry.rs` extraction** — 3256-line `run()` monolith still needs the
   behavior-preserving extraction (§13.3 item 4, §14.4 item 5).
8. **Notifier true process separation** — still in-process (§13.1 item 9,
   §14.4 item 6).
9. **Mint-as-static classification hypothesis** (§14.2 H1) — design
   decision, not fixed.
10. **No commit made** — dirty tree preserved; this append edits only this
    file, no commit.

