# Meteora Invent — Deep Audit vs SOLANA-HFT (2026-12-30)

> **Scope lock:** Audit `https://github.com/mohamedazooz/meteora-invent` (cloned to
> `%TEMP%\meteora-invent-audit`, outside this working tree) against SOLANA-HFT actual Rust
> code. **Report-only outcome: no production code changed.** No mainnet/devnet transaction
> was sent, no live-trading config was touched, nothing was committed or pushed.
> Difference ≠ bug: a finding is called *proven* only with source evidence on both sides.

## A. Executive Summary

### A.1 What Meteora Invent actually is

Invent (`meteora-invent`, pnpm/turbo monorepo, Node ≥22.12, pnpm ≥10) is Meteora's
**token-launch toolkit**: a CLI "Studio" of ~90 single-purpose actions
(`studio/src/actions/**`), thin TypeScript wrappers in `studio/src/lib/**` and
`studio/src/helpers/**`, scaffolds (`scaffolds/fun-launch`, a Next.js launchpad UI), and an
agent skill pack (`skills/meteora/**`). It contains **no protocol math of its own** and **no
Rust**. Every quote/swap delegates to an official TS SDK pinned in `studio/package.json`:

| SDK (Invent `studio/package.json`) | Version | Used by |
|---|---|---|
| `@meteora-ag/dlmm` | `^1.9.14` | DLMM (`lib/dlmm/trading.ts:18`) |
| `@meteora-ag/dlmm-pro-sdk` | `^0.1.4` | DLMM Pro (`lib/dlmm_pro/trading.ts:13`) |
| `@meteora-ag/cp-amm-sdk` | `^1.5.1` | DAMM v2 / cp-amm (`lib/damm_v2/trading.ts:19`) |
| `@meteora-ag/dynamic-amm-sdk` | `^2.0.0` | DAMM v1 (`lib/damm_v1/trading.ts:18`) |
| `@meteora-ag/dynamic-bonding-curve-sdk` | `^2.0.0` | DBC (`lib/dbc/trading.ts:182`) |
| `@meteora-ag/zap-sdk`, `vault-sdk`, `alpha-vault`, `farming-sdk`, `met-lock-sdk`, `dynamic-fee-sharing-sdk`, `presale`, `m3m3` | various | launch/vault products — not trading adapters |

Invent's own code is: config parsing (`helpers/config.ts`, `config-validation.ts`), human-unit
→ lamport conversion (`helpers/common.ts:18`), legacy/v0 transaction sending
(`helpers/transaction.ts`), CLI actions that call one SDK method and
`sendAndConfirmTransaction`, and pool-creation/liquidity-seeding flows. There are **zero**
`*.test.ts` files in the clone (verified by file search); tests exist only as local-validator
`.so` artifacts under `studio/src/tests/artifacts/` (program binaries for
`solana-test-validator`, incl. `lb_clmm.so`, `cp_amm.so`, `dynamic_amm.so`,
`dynamic_bonding_curve.so`). No IDL JSON ships in the Invent tree — IDLs live inside the SDK
packages (`node_modules` was not installed for this audit; see §H "not-run").

### A.2 Value to SOLANA-HFT

1. **Confirmation, not new math.** Invent's per-protocol call patterns (full-consume gate,
   transfer-fee-excluded minimum-out, activation-point checks, `swap2` for cp-amm) match what
   the Rust adapters already implement from the *same* upstream SDKs/programs. This raises
   confidence in the Rust ports; it does not reveal a quote bug.
2. **One real coverage gap: DBC (Dynamic Bonding Curve)** — SOLANA-HFT has no DBC adapter.
   Classified **P3** (new adapter, launchpad-phase pools, §F), not P0/P1.
3. **Two deliberate safety divergences where Rust is stricter than Invent** (DLMM Pro
   ActivationAccess/whitelisted-swapper, DAMM v1 partner-fee + Token-2022 rejection) — Rust
   behaviour is correct per `AGENTS.md` rule 10 (unknown ⇒ reject) and must not be "aligned"
   down to Invent's looser single-wallet CLI behaviour.
4. **Nothing for scanner discovery.** Invent has no pool discovery, classification, or
   monitoring: each action takes one pool address from a hand-edited JSONC config. SOLANA-HFT's
   `arb-pool-filter` + `apps/bot/src/scanner/scan_multi` already implement this (incl. all
   eight focus pairs, §B.6). Porting Invent "discovery logic" is impossible — there is none.

### A.3 What NOT to port

- Studio/Next.js scaffold, launchpad, vault/presale/lock/farming actions (explicitly out of scope).
- Invent's RPC-per-action flow (balance check → fetch pool → unpack mints → epoch/slot/block-time
  fetches → quote → build → `sendAndConfirmTransaction`): sequential network round-trips,
  legacy 1,232-byte transactions, no flash loan, no atomic composition, retry-by-resend
  (`helpers/transaction.ts` `sendOrderedInstructions` explicitly documents giving up atomicity
  across transactions, `helpers/transaction.ts:337`).
- `getAmountInLamports(amount: number|string)` via `decimal.js` on a JS `number`
  (`helpers/common.ts:18-22`): float-adjacent human-unit conversion. Rust integer path is correct.
- Hardcoded example CU price `100000` micro-lamports (`studio/config/dlmm_config.jsonc:12`):
  an example config value, not a fee source. Local priority fee is derived from network
  state (`getRecentPrioritizationFees` path in executor, README "Production operations layer").
- Invent's `modifyComputeUnitPriceIx`-only budget (price without limit) in `lib/*/trading.ts`:
  DLMM Pro/zap paths in Invent itself fix this by simulation sizing (§B.4); local executor
  already has `ComputeUnitLimitMode::Measured` + `tx_budget.rs` headroom sizing.

### A.4 Bottom line

**No P0 or P1 defect in the Rust Meteora adapters was proven by this audit, so no production
code was changed (§G).** The Rust adapters are ports of the same official implementations
Invent wraps (pinned Rust `commons` for DLMM, local cp-amm port for DAMM v2,
`dynamic-amm-quote` for DAMM v1, commons port for DLMM Pro), with stricter fail-closed
gates, integer-only math, cached PDAs, snapshot-coherent quoting, and Tx-V1 atomic
composition that Invent does not attempt. Remaining work is feature work (DBC adapter,
DLMM Pro whitelisted-swapper path) requiring its own ADR/scope — see §I.

---

## B. Protocol Coverage

Program IDs cross-checked: Invent skill refs and `studio/src/utils/constants.ts` vs
`crates/arb-config/src/lib.rs:110-136` — DLMM `LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo`,
DAMM v2 `cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG`, DAMM v1
`Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB`, DLMM Pro
`dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n`, DBC
`dbcij3LWUppWqq96dh6gJWwBifmcGfLSB5D4DuSMaqN` (DBC: Invent only, no Rust adapter).

| Protocol | Invent coverage | SOLANA-HFT coverage | Verdict |
|---|---|---|---|
| DLMM (`lb_clmm`) | swap, create, seed, limit orders, claim fees, positions via `@meteora-ag/dlmm@1.9.14` | Full adapter: decode, PDA cache, bin/bitmap traversal, dynamic fees, exact-in quote via pinned Rust `commons`, swap-ix builder, Token-2022 gates | Rust ≥ Invent for trading; Invent-only = pool creation/limit orders (not arb legs) |
| DLMM Pro | swap (exact-in only), positions/limit orders via `@meteora-ag/dlmm-pro-sdk@0.1.4` (beta) | Full adapter: tick traversal, bitmap extension, activation, transfer fees, exact-in quote, swap-ix builder; `VERIFICATION_STATUS = ReferenceTested` | Rust ≥ Invent; Rust stricter on ActivationAccess (§D.2) |
| DAMM v2 (`cp-amm`) | swap, create (balanced/one-sided), positions, vesting via `@meteora-ag/cp-amm-sdk@1.5.1` | Full adapter: pool decode, vault PDA validation, base/dynamic/scheduler fees, `swap2` builder, collect-fee modes incl. compounding | Parity; Rust adds provenance-drift hard error Invent lacks |
| DAMM v1 (`dynamic_amm` + Dynamic Vault) | swap, create, stake2earn via `@meteora-ag/dynamic-amm-sdk@2.0.0` | Adapter: quote via pinned `dynamic-amm-quote`, swap-ix builder; rejects partner-fee pools, Token-2022 mints, stable/depeg math | Rust stricter (fail-closed); Invent relies on SDK's own handling |
| DBC | create config/pool, swap (incl. transfer-hook `swap2`), claim fees, migrate → DAMM v2/v1 via `@meteora-ag/dynamic-bonding-curve-sdk@2.0.0` | **No adapter.** Only Pump bonding-curve (`arb-pump`) and DAMM-v2-as-graduation-target exist | **Gap — P3 new adapter (§F), not a bugfix** |

### B.1 DLMM — Invent specifics

- Discovery of bins: `dlmmPool.getBinArrayForSwap(swapForY)` (default count 4) then
  `swapQuote(amountIn, swapForY, slippageBps, binArrays, false /*partialFill*/, 3 /*maxExtra*/)`
  (`lib/dlmm/trading.ts:54-63`); `swap({... binArraysPubkey: quote.binArraysPubkey})`.
- Local equivalent: `quote_account_keys` + `max_bin_arrays` cap (`mainnet()` = 4,
  `crates/arb-meteora-dlmm/src/lib.rs:701`), bitmap-extension-aware traversal, and
  `commons::quote_exact_in` admission (`:1386-1392`, `:2627-2769`). Local cap is configurable;
  Invent's 4+3 is an SDK default, not a protocol constant.

### B.2 DAMM v2 — Invent specifics

- `CpAmm.getQuote({inAmount, inputTokenMint, slippage /*percent*/, poolState, currentTime,
  currentSlot, inputTokenInfo, outputTokenInfo, tokenADecimal, tokenBDecimal})`
  (`lib/damm_v2/trading.ts:82-94`); Token-2022 mints pass `{mint, currentEpoch}`, classic
  mints pass `null`. Swap via `cpAmm.swap({..., tokenAProgram: getTokenProgram(tokenAFlag), ...,
  referralTokenAccount: null})` (`:106-120`) — i.e. the legacy `swap`, while the SDK also
  offers `swap2` (ExactIn/PartialFill/ExactOut) per `skills/meteora/references/damm-v2.md`.
- Local: builds `swap2` directly (discriminator `sha256("global:swap2")[:8]`,
  `crates/arb-damm-v2/src/lib.rs:58-64`), validates vault PDAs from mint+pool seeds
  (`:195-219`), rejects Token-2022 wrapped SOL (`:266`), and hard-errors on quote→build
  digest drift (`:1213-1221`) — a guard Invent's fresh-RPC-per-call flow cannot even express.

### B.3 DAMM v1 — Invent specifics

- `AmmImpl.create(...)` → `pool.updateState()` → `pool.getSwapQuote(mint, amountIn, slippage)`
  → `pool.swap(user, mint, amountIn, minOut)` (`lib/damm_v1/trading.ts:34-63`), with
  `as any` casts because the SDK pins its own web3.js copy.
- Local: `dynamic-amm-quote::compute_quote` port with independent-Python differential tests
  (`crates/arb-meteora-damm-v1/src/lib.rs:1405-1438`); explicitly rejects pools with
  `PartnerInfo.fee_numerator != 0` (`:561`), Token-2022-owned mints (`:509`), and stable/depeg
  pools whose math the pinned crate does not model (module docs `:26-32`). These rejections
  are the correct fail-closed behaviour; Invent's wrapper would quote them through the SDK
  (whose `updateState()` also mutates pool state from a fresh RPC read, unsuitable for a
  snapshot-coherent atomic builder).

### B.4 DLMM Pro — Invent specifics (beta)

- SDK `0.1.4`, program `dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n` mainnet **and** devnet,
  access registry `regUFehW9oycnaV2auYyfqyYjKG1W1uLNT7rtUeemQr` (token badges) —
  `skills/meteora/references/dlmm-pro.md`. Exact-in only; `quoteExactIn` throws
  `LiquidityIsZero` / `InvalidActivationAccess`; swapper-relevant: the SDK knows the wallet.
- Invent swap wrapper checks `quote.amountLeft.isZero()` (`lib/dlmm_pro/trading.ts:44`) and
  derives `minimumOutputAmount` from `quote.transferFeeExcludedOutAmount × (10000−slippageBps)/10000`
  (`:49-52`) — exactly the local full-consume gate (`crates/arb-meteora-dlmm-pro/src/lib.rs:3104-3107`)
  and transfer-fee-excluded output (`:3116`).
- Invent's DLMM Pro utils add simulation-based CU sizing (`lib/dlmm_pro/utils.ts:394,465-482`:
  probe at 1.4M, limit = min(ceil(units×1.2), 1.4M)) and explicit "no builder adds compute
  budget" warnings. Local executor already implements the same pattern generically
  (`ComputeUnitLimitMode::Measured`, `crates/arb-executor/src/engine/cycle.rs:188-192`;
  `crates/arb-executor/src/tx_budget.rs:276-347` clamp `[1, 1_400_000]` with headroom).
- Beta limits (Invent skill): tickPrice precision bug ≤0.1.3 below tick ≈ −200k (fixed 0.1.4);
  positions up to 45 ranges; limit orders up to 25 ticks/side; `OnlyY` fee collection needs
  WSOL/USDC/token badge for Y; Token-2022 mints with extensions beyond transfer-fee/metadata
  need a badge (`UnsupportedMint`). Local integer tick math
  (`get_sqrt_price_from_tick_id`, `crates/arb-meteora-dlmm-pro/src/lib.rs:857-900`) has no
  float/Decimal precision path to regress.

### B.5 DBC — Invent specifics (no Rust counterpart)

- Curve phases: partner config → creator virtual pool → trading along curve → graduation at
  `migrationQuoteThreshold` → DAMM v2 (migrationOption 1; DAMM v1 only for pre-2.0 configs).
- Swap: `swapQuote({virtualPool, config, swapBaseForQuote, amountIn, slippageBps, hasReferral,
  currentPoint, eligibleForFirstSwapWithMinFee:false, ...getSwapQuoteTransferFees(...)})`
  (`lib/dbc/trading.ts:229-239`); transfer-hook pools must use `swap2WithTransferHook`
  (`:248`), plain `swap` rejects them. Migration to DAMM v2 needs two position-NFT keypairs
  co-signing (`skills/.../dbc.md` "migrateToDammV2 returns {transaction, first..., second...}").
- For SOLANA-HFT this is a *new venue* whose pools are pre-graduation bonding curves: price is
  a deterministic curve of quoteReserve, liquidity is effectively the curve itself, and the
  "second leg" for atomic arb would be the migrated DAMM v2 pool of the same pair (which
  exists only after graduation, when the DBC pool is dead). No evidence was found in Invent
  (no scanner, no profitability data) that DBC legs improve atomic arb; see §F (P3).

### B.6 Scanner / ~100-pool coverage — local state (Invent: none)

Focus pairs are already catalogued and live-verified in
`crates/arb-pool-filter/src/majors.rs`: WSOL `So111…112` (:38), USDC `EPjFW…` (:40),
USDT `Es9vM…` (:42), WBTC `3NZ9J…` (:61), JUP `JUPyi…` (:73), ZEC `A7bdi…` (:106),
ANT `ANTBT…` (:110), NVDAx `Xsc9q…` (:114), PUMP `pumpC…` (:118); pairs SOL/USDC, SOL/USDT,
JUP/SOL, WBTC/SOL, ZEC/SOL, ANT/USDC, NVDAx/SOL, WSOL/PUMP at `:197-221` and asserted at
`:510-530` ("verified live via on-chain MPL metadata"). Discovery is dynamic (DEX APIs +
program-account scans, `majors.rs:3-11` module docs; `apps/bot/src/scanner/scan_multi/discovery.rs`
batched `getMultipleAccounts` at 100/batch `:1337-1347`), with static/hot gates classifying
tradable vs dead/incomplete (`crates/arb-pool-filter/src/static_gate.rs`, `hot_gate.rs`:
zero-active-bin DLMM rejected, WS-dirty/silence breakers, Kamino liquidity cap). **No Invent
logic conflicts or improves this lifecycle; none was ported (§F P2 = none).**

---

## C. Code Comparison

### C.1 Per-protocol comparison table

| Component | SOLANA-HFT (Rust) | Meteora Invent (TS) | Difference | Risk if ported naïvely | Recommended action |
|---|---|---|---|---|---|
| DLMM decode/layout | `decode_lb_pair/decode_bin_array/decode_bitmap_extension` (`arb-meteora-dlmm/src/lib.rs:733,750,764`) via pinned `commons` rev `1532e540…` (`Cargo.toml:96`) | SDK `DLMM.create()` decodes via Anchor coder | Same upstream source; Rust adds owner/disc/layout checks | None — already same source | None |
| DLMM PDA | Cached derivation (`pda.rs:1-80`, capacity 16,384, stats at `lib.rs:728`) | SDK `findProgramAddress` per call, no cache in Invent code | Rust faster on hot path | Porting TS pattern would regress perf | None (Rust superior) |
| DLMM quote | `commons::quote_exact_in`, full-consume admission (`lib.rs:1350-1392,2627ff`), dynamic fee per-bin (`:2126,2332ff`) | `swapQuote(...,false,3)` (`trading.ts:54`) | Equivalent semantics; Rust exposes no partial-fill path | None | None |
| DLMM swap ix | `build_swap_instruction` (`lib.rs:2868`), remaining accounts from quote keys, bin-array cap enforced (`:902-905,2911`) | SDK `swap({binArraysPubkey})` legacy Tx | Rust ix is TxV1/atomic-ready; Invent Tx is standalone 1232 B | Legacy Tx cannot join flash bundle | None |
| DLMM fees | Base+volatility from `LbPair` state, Token-2022 transfer-fee gross-up (`:1520-1548,2780-2850`) | SDK `quote.fee/protocolFee` | Same formulas (same commons lineage) | None | None |
| DAMM v2 decode | Snapshot decode + vault-PDA validation (`arb-damm-v2/src/lib.rs:146,195-230`) | `fetchPoolState` (Anchor) | Rust validates PDA↔state binding; TS trusts fetched account | Skipping PDA check risks wrong-vault pool | None |
| DAMM v2 quote/fees | Local cp-amm port: base/scheduler/dynamic fees with pre/post-swap reference cycle (`fees.rs:72-131,246-263`), ceiling scaling (`:640-655` test) | `cpAmm.getQuote` needs caller-supplied `currentTime/currentSlot` + TokenInfo | Rust derives point from snapshot clock (`lib.rs:242-249`); Invent trusts caller RPC reads | Wrong clock ⇒ wrong dynamic fee | None |
| DAMM v2 swap ix | `swap2` disc+data 25 B (`lib.rs:58-64,1255-1258`), provenance-drift hard error (`:1219-1221`) | `cpAmm.swap` legacy (not `swap2`) | Rust uses newer ix + drift guard | Legacy swap lacks ExactOut/PartialFill modes | None |
| DAMM v1 quote | `dynamic-amm-quote` port + Python differential (`lib.rs:1405ff`); rejects partner-fee/Token-2022/stable (`:509,561`) | SDK `getSwapQuote` after `updateState()` mutation | Rust stricter & snapshot-coherent | Quoting partner-fee pools understates fees | None (keep rejections) |
| DLMM Pro decode | `decode_pool/decode_tick_array/decode_bitmap_extension` (`arb-meteora-dlmm-pro/src/lib.rs:337,509,563`), extension tails | SDK 0.1.4 Anchor decode | Same layouts; Rust rejects unknown activation modes (`:2600-2604`) | — | None |
| DLMM Pro quote | Integer tick walk, `amount_left!=0` reject (`:3104`), transfer-fee-excluded out (`:3116`) | `quoteExactIn` + `amountLeft` check (`trading.ts:38-49`) | Equivalent; Rust no Decimal/float tick path | TS ≤0.1.3 tickPrice precision loss | None |
| DLMM Pro activation | Conservative not-whitelisted reject (`:2619-2634`) | SDK checks actual `swapper` (`InvalidActivationAccess`) | Rust misses whitelisted-swapper opportunities; safe default | Allowing without wallet-aware API = unsafe | P2 future: wallet-aware quote (ADR) |
| DLMM Pro swap ix | `build_swap_instruction` (`:3285`), memo account pinned in tests (`:3787`) | SDK `pool.swap` legacy Tx, builders add no CU budget (skill gotcha) | Rust ix atomic-ready; CU handled by executor | Legacy Tx + default 200k CU fails wide swaps | None |
| DBC (all) | — | SDK curve quote/swap/migrate (`trading.ts:182ff`) | Entire venue missing in Rust | Curve/migration/hook complexity; pre-graduation only | P3 new adapter (§F) |
| Tx construction | TxV1 ≤4096 B, Jito v1-only dispatch (`arb-executor/src/lib.rs:311-324`), Measured CU sizing (`tx_budget.rs`) | Legacy/v0 1232 B, `sendAndConfirmTransaction`, CU price only in most wrappers | Invent cannot compose Kamino flash→swap→repay | Single-swap ≠ atomic-ready | None |
| Errors | Typed `ArbError` (Decode/Protocol/Risk), fail-closed | `throw new Error(string)` | Rust classifies for funnel/retry policy | String errors lose retry semantics | None |

### C.2 Quote-engine assessment (perf without accuracy loss)

- **Reusable decoded state:** Rust quotes from `SnapshotView` (one coherent slot view);
  Invent re-fetches pool + mints + epoch + slot/block-time per action (e.g.
  `lib/damm_v2/trading.ts:44-80` — five sequential RPC calls before quoting). Rust is
  structurally faster and slot-coherent; no Invent technique improves it.
- **Traversal:** DLMM bin walk and DLMM Pro tick walk are bounded by configured caps
  (DLMM `max_bin_arrays`, DLMM Pro tick-array cap at `new()` `:2823`) with exhausted-supply
  rejection — stricter than Invent's SDK-default fetch counts.
- **Closed-form sizing:** local analytical solver (`arb-strategy/src/analytical.rs`,
  Möbius segment composition) operates on exact integer quotes; Invent has no sizing at all
  (fixed human `amountIn` from config). Nothing to port.
- **Benchmarks:** no before/after measurement is claimed (§E). Invent was not installed/run
  (no `node_modules`; installing a launchpad monorepo to benchmark a CLI wrapper would not
  measure a Rust hot path). Local targeted tests complete in milliseconds (§H).

### C.3 Atomic-arbitrage compatibility

Verified in local executor (not Invent): Kamino flash source → adapter swap instructions →
repay, composed as one TxV1 with final-asset SOL/WSOL accounting
(`crates/arb-executor/src/engine.rs:114-158` flash/tip wiring, `:231-250` repayment/tip
fields; `engine/cycle.rs:86,168,188-192,266-269` CU-budget + simulation gate;
`engine/multihop.rs:365,516,735,812` multi-hop composition; `arb-executor/src/lib.rs:311-324`
v1-only Jito routing, 4096 B cap). Invent composes nothing: each action is one legacy
transaction, and its most advanced helper (`sendOrderedInstructions`,
`helpers/transaction.ts:337`) documents that splitting "gives up atomicity". **Invent swap
support therefore does not imply atomic readiness, and no Invent tx-construction code was
ported.**

### C.4 Fee accuracy

Local: protocol fees come from decoded pool state (DLMM dynamic fee at `lib.rs:2126`;
DAMM v2 scheduler/dynamic at `fees.rs:235,246-263`); Token-2022 transfer fees applied
gross/net (`arb-meteora-dlmm/src/lib.rs:2780-2850`; DLMM Pro `:2779,3083,3116`); Kamino flash
fee from reserve SF60 → ppm ceiling conversion (`arb-pool-filter/src/types.rs:423-425`,
`arb-strategy/src/evaluation.rs:63-104` live fraction, `analytical.rs:640-673` incl. minimum
fee); priority fee from network percentiles and Jito tip from tip-floor/landing policy
(`arb-executor` `landing.rs`, `tip_floor`). One synchronized snapshot feeds sizing and
execution (quote provenance digests rechecked at build, §C.1). Invent has no fee ledger:
SDK `totalFee` aggregates are logged, CU price is a config literal, and there is no
flash/priority/tip accounting. **No hardcoded Invent fee value was ported; none exists to port.**

---

## D. Critical Findings

### D.1 Proven bugs in SOLANA-HFT Meteora adapters? — None found

No P0/P1 defect was proven. Specifically re-checked against Invent/SDK behaviour:

1. **Partial-fill admission (DLMM):** Invent passes `isPartialFill=false`
   (`lib/dlmm/trading.ts:54`); Rust treats commons `Ok` as full-fill and documents why
   (`lib.rs:1389-1392`). Aligned.
2. **DLMM Pro unconsumed input:** Invent throws on `amountLeft != 0`
   (`lib/dlmm_pro/trading.ts:44`); Rust rejects identically (`:3104-3107`). Aligned.
3. **DAMM v2 activation point:** Invent relies on SDK `getQuote` clock params; Rust rejects
   pre-activation pools (`arb-damm-v2/src/lib.rs:176-180`). Rust stricter, correct.
4. **Tick-price precision:** Invent SDK ≤0.1.3 lost precision below tick −200k (its own skill
   doc). Rust uses integer sqrt-price tables/log inversion (`:857-900`) — not affected.
5. **CU budget absence in SDK builders:** flagged by Invent's own DLMM Pro skill; local
   executor sizes CU by simulation in Measured mode (§C.2). Not a Rust bug.

### D.2 Known divergences (deliberate, fail-closed — not bugs)

| # | Divergence | Evidence | Disposition |
|---|---|---|---|
| 1 | DLMM Pro ActivationAccess pools always rejected at quote (swapper treated as not-whitelisted) | `arb-meteora-dlmm-pro/src/lib.rs:2627-2628` comment "conservative = not whitelisted" | Correct under AGENTS.md rule 10. P2 opportunity: wallet-aware activation check needs interface change + ADR (§F) |
| 2 | DAMM v1 partner-fee pools rejected (pinned quote crate lacks partner-fee bucket) | `arb-meteora-damm-v1/src/lib.rs:561` | Correct fail-closed; quoting would understate fees |
| 3 | DAMM v1 Token-2022 mints rejected; DAMM v2 Token-2022 WSOL rejected | `arb-meteora-damm-v1/src/lib.rs:509`; `arb-damm-v2/src/lib.rs:266` | Correct; unsupported extensions ⇒ reject |
| 4 | DLMM unsupported `collect_fee_mode` rejected rather than assumed | `arb-meteora-dlmm/src/lib.rs:506-512` (+ test `:3100`) | Correct |

### D.3 Risks in Invent itself (why auto-porting would be harmful)

1. **Human-unit float conversion:** `getAmountInLamports(number|string)` multiplies
   `Decimal(amount)` by `10**decimals` (`helpers/common.ts:18-22`) — a JS `number` input like
   `0.1` (seen in `dlmm_config.jsonc:134`) carries binary-float error before conversion.
2. **No slot coherence:** pool state, mint info, epoch, slot, and block-time are fetched in
   separate RPC calls (`lib/damm_v2/trading.ts:44-80`); quotes can mix slots. Rust snapshot
   views exist precisely to prevent this.
3. **Blind resend semantics:** `sendAndConfirmTransaction(..., maxRetries: 3)` on value-moving
   swaps (`lib/dlmm/trading.ts:77-84` etc.) with no idempotency key; local executor implements
   no-blind-retry signed-tx journaling instead.
4. **Legacy-only envelopes:** 1,232-byte legacy/v0 transactions cannot carry
   flash→multi-swap→repay atomic routes; `sendOrderedInstructions` splits sequences across
   transactions and states atomicity is given up (`helpers/transaction.ts:337` docblock).
5. **Beta DLMM Pro SDK:** 0.1.4 is explicitly beta (skill header); several builders throw on
   unsupported mint extensions/badges — adopting Invent's wrapper would import that surface
   without the Rust adapter's typed rejections.

### D.4 Hardcoding review

Invent: program IDs in `utils/constants.ts` include a **localhost** DLMM program
(`LbVRzDTvBDEcrthxfZ4RL6yiq3uZw8bS6MwtdY6UhFQ`) alongside mainnet — correct for its test
validator, dangerous if copied into a mainnet adapter (local pins are mainnet-only in
`arb-config/src/lib.rs:110-136` with byte-form duplicates + pin tests). Config examples embed
fee/CU literals (§A.3). No secrets were found in Invent files inspected for this audit; its
`.env.example` pattern was not copied anywhere. Local focus-pair mints in `majors.rs` are
catalogue constants with live-verification provenance (§B.6), used for discovery only —
quotes always read live mint state.

---

## E. Performance Opportunities

No code was changed, so there are no before/after measurements to claim — and none are
invented here.

| Opportunity examined | Invent behaviour | Local state | Verdict |
|---|---|---|---|
| PDA caching | None (SDK derives per call) | Cache 16,384 entries, stats exposed (`pda.rs`) | Already done |
| Re-decode avoidance | Re-fetch + re-decode per action | Decoded `SnapshotView` reused across quote workers | Already done |
| CU sizing by simulation | Present only in DLMM Pro utils + zap helper (`utils.ts:465-482`, `transaction.ts:264-299`) | Present generically (Measured mode, `tx_budget.rs`) | Already done |
| Bin/tick traversal limits | SDK defaults (4 arrays + 3 extra) | Configurable caps with exhaustion rejection | Already done |
| Exact-in/out | DAMM v2 `swap2` ExactOut available in SDK; Invent wrapper uses legacy exact-in `swap` | Exact-in admission everywhere (arb needs exact-in sizing); ExactOut not required by executor | No action |

Invent's per-action RPC fan-out (§C.2) is strictly slower than the local snapshot path;
the only "perf" lesson is negative: do not adopt it.

---

## F. Rust Porting Plan

| Priority | Item | Source in Invent | Effort / risk | Decision |
|---|---|---|---|---|
| — | DLMM / DAMM v2 / DAMM v1 / DLMM Pro quote+swap | SDK wrappers | — | **Already ported** from same upstream sources; reuse current Rust. No port. |
| **P3** | DBC adapter (curve quote/swap, config decode, transfer-hook variant, migration-state read) | `@meteora-ag/dynamic-bonding-curve-sdk` via `lib/dbc/trading.ts` | **Large**: new crate, curve math port (no official Rust SDK known), fee scheduler + dynamic fee, hook extra accounts, graduation detection; pools are pre-migration launchpad curves | Deferred. Revisit only with evidence of profitable DBC↔DAMM-base atomic routes and an ADR. Never auto-ported here |
| **P2** (future, ADR-gated) | DLMM Pro ActivationAccess: allow quote when the *executing wallet* is whitelisted | SDK `quoteExactIn({swapper})` / `InvalidActivationAccess` | Medium: `DexAdapter` quote API has no signer parameter; touches shared interface ⇒ Architecture Owner ADR per `AGENTS.md` rule 3 | Not implemented (interface change, evidence = opportunity loss only, no bug) |
| P2 | Scanner changes from Invent | — | — | **None available**: Invent has no discovery/classification/monitoring logic to port (§B.6) |
| P3 (never) | Studio actions, scaffolds, vault/presale/lock/farming/zap, launchpad UI | `studio/`, `scaffolds/` | — | Out of scope by instruction; not trading-adapter logic |

No new dependencies, no public-interface changes, no live-trading behaviour changes.

---

## G. Implementation

**No production code was implemented.** Rationale (per task rule: "If evidence weak,
implement nothing and say so — report-only is acceptable"):

- Every Meteora trading path in Invent is a wrapper over an official TS SDK whose Rust
  counterpart already exists in SOLANA-HFT (pinned `commons` `1532e540…` for DLMM,
  cp-amm port for DAMM v2, `dynamic-amm-quote` for DAMM v1, commons port for DLMM Pro),
  with equal-or-stricter semantics proven in §C–D.
- The only genuine gaps (DBC venue, wallet-aware DLMM Pro activation) are **P3/P2 feature
  work**, not P0/P1 bugfixes; P3 is never automatic and P2 here requires a shared-interface
  ADR. Implementing either inside this audit would violate the smallest-complete-change rule.
- The working tree was already heavily dirty in exactly the relevant files
  (`git diff --stat` at audit start: 17 files, +3,727/−193 across scanner/executor/Meteora
  adapters). Adding speculative changes on top would risk destroying/conflicting with that
  uncommitted work. The sole file added by this audit is this report.

Changed files (this audit): **only** `docs/reports/METEORA-INVENT-DEEP-AUDIT.md` (new).

---

## H. Testing Evidence

All tests offline (no RPC, no devnet, no mainnet transaction). Commands run 2026-12-30 on the
pre-existing dirty tree (branch `audit/main-engineering-hardening`, HEAD
`31d22406d91c062d6d819336e6aba2a28d752505`):

| Check | Command | Result |
|---|---|---|
| Format | `cargo fmt --all -- --check` | **PASS** (exit 0, no diffs) |
| Targeted Meteora + pool-filter | `cargo test -p arb-meteora-dlmm -p arb-damm-v2 -p arb-meteora-damm-v1 -p arb-meteora-dlmm-pro -p arb-pool-filter` | **PASS — 233 passed, 0 failed** (DLMM 18+56+1+1, DAMM v2 53+14+9, DAMM v1 9+3 differential, DLMM Pro 14+4 differential, pool-filter 51) |
| Workspace | `cargo test --workspace` | **PASS — 1,507 passed, 0 failed, 2 ignored** |
| Clippy | `cargo clippy --workspace --all-targets -- -D warnings` | **PASS** (exit 0; compiler emitted only incremental-cache lock notes from a concurrent process using `target\debug\incremental`, no warnings) |

Existing differential/offline evidence relied upon (not re-run beyond the suites above):
DLMM SDK historical vectors + live-slot vector (`arb-meteora-dlmm/tests/sdk_historical_vector.rs`,
`live_slot_vector.rs`), DAMM v1 independent-Python differential
(`arb-meteora-damm-v1/tests/differential.rs`, `lib.rs:1405ff`), DLMM Pro differential
(`arb-meteora-dlmm-pro/tests/differential.rs`), DAMM v2 mainnet-pool fixture
(`arb-damm-v2/tests/fixtures.rs`).

**Not run / not verified (stated plainly):**

- Invent TS code was **not installed or executed** (no `pnpm install`; creating
  `node_modules` for a launchpad monorepo was unnecessary to prove the wrappers delegate to
  SDKs, and its test-validator flows require keys/funding). No TS-vs-Rust differential run
  was performed; comparisons are source-level against the same upstream SDKs/programs.
- No allocation/throughput benchmarks were run (no code changed; §E).
- No devnet/mainnet RPC reads were made for this audit; focus-pair mint provenance is the
  in-repo live-verification record in `majors.rs:510-520`, not a fresh check.
- DLMM knowledge-base topic pages `01`–`08` were **not** re-read line-by-line: no DLMM code
  was edited, and the KB `README.md` + pinned-rev check (rule for editing) were satisfied.
  This is a disclosure, not a claim of full KB review.

---

## I. Remaining Work

1. **DBC adapter (P3, ADR first):** scope curve-math source (official Rust SDK existence must
   be re-verified before any port), config/pool layouts, transfer-hook `swap2` account
   order, graduation→DAMM-v2 successor detection, and measured evidence that DBC legs
   (`dbcij3LWUppWqq96dh6gJWwBifmcGfLSB5D4DuSMaqN`) appear in profitable atomic routes before
   writing code. Invent's `lib/dbc/trading.ts` + skill ref are the starting checklist, not a
   port source to transliterate.
2. **DLMM Pro wallet-aware activation (P2, ADR-gated):** design a signer-aware guard at the
   executor/build layer (keep quote fail-closed by default) so whitelisted-swapper pools are
   not permanently excluded. Requires shared-interface approval (`AGENTS.md` rule 3).
3. **Differential TS↔Rust vectors (optional assurance):** if deeper parity proof is wanted,
   run `@meteora-ag/dlmm@1.9.14` / `cp-amm-sdk@1.5.1` / `dlmm-pro-sdk@0.1.4` quote functions
   offline against the existing Rust fixtures (same pool snapshots, fixed clock/slot) and
   diff `amount_out`/fees. Expected diffs: none for exact-in full-consume cases; classify
   any DAMM v2 legacy-`swap` vs `swap2` rounding separately.
4. **Scanner pool-count goal (~100 qualified pools):** progress belongs to the existing
   `arb-pool-filter`/`scan_multi` lifecycle (discovery inventory quality, venue coverage),
   not to Invent. No Invent-derived change applies.
5. **DLMM Pro beta tracking:** re-check `@meteora-ag/dlmm-pro-sdk` changelogs (post-0.1.4)
   before relying on new SDK behaviours; Rust adapter follows the program/commons, not the
   TS beta wrapper.

### Git disclosure

- SOLANA-HFT before: branch `audit/main-engineering-hardening`, HEAD
  `31d22406d91c062d6d819336e6aba2a28d752505`, 30 modified + 12 untracked paths (full list in
  §H / audit transcript; snapshot saved to `%TEMP%\hft-before.txt`).
- SOLANA-HFT after: identical pre-existing dirty set **plus only**
  `docs/reports/METEORA-INVENT-DEEP-AUDIT.md` (untracked). No pre-existing change was lost,
  reverted, or reformatted (`cargo fmt --check` clean throughout).
- Invent clone: `%TEMP%\meteora-invent-audit` (outside the repo, shallow `--depth 50`),
  remote `https://github.com/mohamedazooz/meteora-invent.git`, branch `main`, HEAD
  `bdc994c3f9e91253a419fd27e6d9f95d77aaba7c` ("Merge pull request #88 … dlmm-pro-studio").
  No clone artifacts exist inside SOLANA-HFT.
- **No commit, no push, no mainnet/live transaction, no live-trading config change.**
