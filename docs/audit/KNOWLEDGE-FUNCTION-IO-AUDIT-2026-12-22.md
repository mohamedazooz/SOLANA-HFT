# SOLANA-HFT ? Knowledge-Driven Function I/O Audit
Date: 2026-12-22

Reference: C:\Users\azoozz\Projects\solana-info\Solana-DeFi-Knowledge
Target: mohamedazooz/SOLANA-HFT
Scope: Phase 1 ? normalized quote, flash-loan terms, exact-in route evaluation, and transaction composition.

## Source-of-truth rules
- The solana-info/Solana-DeFi-Knowledge tree is the reference; this audit does not edit it.
- The SOLANA-HFT/main-knowledge copy is treated as an in-repository mirror, not a substitute for the source tree.
- Pinned SDK/program source takes precedence over generic prose where rounding, fee side, transfer-fee treatment, or account ordering differs.
- Unknown or unsupported protocol state must reject; it must not be represented as a valid zero fee or zero output.

## Function I/O contract findings

### 1. DexAdapter::quote_exact_in
Input contract: pool, immutable coherent SnapshotView, gross exact-in amount in raw token units, and explicit SwapForY direction.
Output contract: ProtocolQuote must consume the full requested gross input; return nonzero user-received output; identify the fee mint as one of the two route mints when a fee exists; report input/output Token-2022 transfer fees in their correct mints; preserve quote direction; and provide checked fee/output derivations.

Defect found: the fixed two-leg evaluator rejected partial exact-in consumption, but evaluate_multi_hop_route_validated accepted any positive amount_out without checking consumed_input == current_amount. A partial-fill adapter could therefore produce a positive downstream path while the evaluator continued to account against the full original loan.

Correction: added ProtocolQuote::validate_exact_in(requested_input, input_mint, output_mint, swap_for_y) and applied it to fixed two-leg evaluation, multi-hop exact evaluation, Bellman graph transitions, exact route amount evaluation, segment-prefix quote chaining, and two-leg/multi-hop transaction composition.

The validator rejects partial consumption, zero output, mismatched direction, identical route mints, fee mints outside the route when a trade fee exists, input transfer fee greater than gross input, arithmetic overflow in output-before-transfer-fee or gross-trade-fee derivation, and creator-fee mint/side disagreement.

### 2. FlashLoanTerms
Input contract: lender returns principal, repayment principal, origination fee, loan mint, required accounts, and snapshot provenance.
Output contract: economics and built instructions must agree on the exact principal and fee.

Defect found: FlashLoanTerms::total_repayment() used repay_amount, while the Kamino instruction builder encoded principal for both borrow and repay. A malformed or mutated terms value could make profitability use a different repayment principal than the instruction pair.

Correction:
- added FlashLoanTerms::validate() requiring principal > 0, repay_amount == principal, and checked principal-plus-fee arithmetic;
- made total_repayment() derive from principal + origination_fee;
- validate terms in fixed and multi-hop evaluators, Bellman sizing, executor sizing probe, Kamino instruction construction, and both transaction composers;
- transaction composers recheck evaluated loan amount, mint, and total repayment against flash-loan terms.

### 3. Transaction composition I/O
Composition now revalidates evaluated quotes and terms instead of trusting a mutable plan:
- plan principal and loan mint must match flash terms;
- recorded total repayment must match principal + fee;
- exact-in amount, route mints, and direction must still match each quote;
- two-leg and multi-hop mint chains must be continuous and close on the loan mint;
- minimum output cannot exceed the corresponding evaluated quote;
- closing minimum output must still cover repayment.

The transaction fixture was corrected so loan mint, intermediate mint, and hop directions represent a valid closed route. No production secrets or environment values were changed.

## Protocol adapter cross-check matrix

| Adapter | Inputs checked | Output semantics checked | Reference |
|---|---|---|---|
| Meteora DLMM | LbPair, bin arrays, bitmap extension, mint accounts, clock/epoch, direction, gross input | pinned commons::quote_exact_in nets Token-2022 input and output transfer fees; adapter reconstructs output transfer fee from net receipt using the included-amount helper; protocol fee is a subset of gross trade fee; fee_mint follows collect_fee_mode | pinned dlmm-sdk revision 1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1 |
| Meteora DAMM v2 | pool/config/mints/vaults, point/time state, direction, gross input | input and output transfer fees excluded separately; dynamic/trading fee is applied on configured side; protocol split is an allocation of trading fee, not a second trader debit | pinned cp-amm dependency and local source/IDL notes |
| Raydium CLMM | pool/config/tick arrays/bitmap extension/mints/epoch, direction, gross input | input transfer fee removed before tick walk; output transfer fee removed from gross swap output; LP/protocol/fund split reconciles to trade fee; fee mint follows on-chain fee side | pinned Raydium CLMM source revision recorded in adapter comments and knowledge notes |
| Raydium CPMM | pool/config/vaults/mints/observation/epoch, direction, gross input | input transfer fee removed before curve; output transfer fee removed after curve; LP/protocol/fund and creator fee kept distinct; creator fee side follows pinned cp-swap semantics | pinned Raydium cp-swap source revision recorded in adapter comments and knowledge notes |
| Kamino kLend | reserve snapshot, market, mint/vaults, amount, reserve fee SF, status/emergency/liquidity | Fraction U68F60 fee math mirrors exclusive no-referrer path; fee is separate from principal; 0.001% is a local floor/example, not a protocol-wide constant; disabled sentinel and unsupported mint conditions reject | pinned klend-interface helpers and local reserve fixture tests |

## Important semantic invariant: fee ledger vs profit
All four DEX quote adapters return amount_out after pool fees and supported Token-2022 transfer fees. DEX fee ledger entries are therefore diagnostic allocations; the route net-profit equation must not subtract those quote-embedded fees again. Flash-loan fee and external lamport costs remain separate deductions. This is consistent with ATOMIC-ARBITRAGE-AND-FEE-LEDGER.md.

## Tests and verification
- cargo fmt --all completed successfully after changes.
- cargo test --workspace --locked --offline was attempted. The first run exposed the missing SegmentHop mint lookup, which was corrected by resolving the pool mint pair from the same snapshot. A later run exposed the old arb-tx fixture mint mismatch, which was corrected.
- cargo test -p arb-tx --locked --offline completed successfully after the fixture correction: 32 unit tests, 12 composition integration tests, and 10 two-pool DLMM integration tests passed.
- A subsequent full-workspace test was started after binding SwapForY into the validator, but the local Remote Desktop command service timed out while returning the run result. The final workspace result and Clippy result remain unverified and must be rerun.
- No commit, push, PR, or deployment was performed.

## Remaining audit scope
This is Phase 1, not a claim that every public/private function in the repository has been audited. The next phases must enumerate and reconcile all function input/output contracts in:
1. protocol decoders, PDA derivation, pool/account discovery, and snapshot hydration;
2. per-protocol math helpers (DLMM bin walk, DAMM v2 schedulers/curve, CLMM tick walk, CPMM fee/curve math);
3. route optimizer, sizing bounds, cost conversion, and fee-ledger journal;
4. transaction account discovery, ATA/WSOL setup/close, instruction builders, V1 message encoding, simulation, signer policy, and submit/confirmation;
5. RPC/WS provider interfaces, reconnect/replay, snapshot coherence, and scanner funnel inputs/outputs.

Each phase must add regression vectors tied to pinned official source/IDL and update this report with exact function paths and test evidence.

## Addendum 2026-12-22 (all-adapters execution): O-001 + DAMM v1 adapter

Locked user decisions for this execution stream: copy only verified
facts from the code and knowledge trees; Kamino-only atomicity; Kamino
KLend as the only flash-loan source; implement every venue adapter;
target Canary after the documented gates. Skill:
`C:\Users\azoozz\.cursor\skills\solana-hft-all-adapters-canary\SKILL.md`.

### Verification status update

- The previously unverified full-workspace run was rerun:
  `cargo test --workspace --locked --offline` green at the pre-existing
  branch baseline (1008 passed, 0 failed), and again after the changes
  below (1020 passed, 0 failed). `cargo fmt --all -- --check` clean.

### O-001 closed (S1, see `KNOWN_ISSUES.md`)

- `sendTransaction` is single-attempt in
  `arb-provider::PooledRpcTransport::call_with_failover`: after any
  network attempt the outcome is final; endpoint-selection failures
  before dispatch (cooldown/quota/unsupported) still fail over.
- `apps/bot` `send_signed_wire` no longer falls back to a direct
  `call_url` dispatch; the dead `rpc_url` field was removed from
  `KeypairSubmitter`. Ambiguous failures reconcile by signature through
  the pre-dispatch durable journal.
- Regression tests:
  `send_transaction_never_blind_retries_after_ambiguous_failure`
  (provider) and
  `send_transaction_is_single_attempt_and_never_blind_retries_on_failover`
  (bot; replaces the former failover-expecting test).

### New adapter: `arb-meteora-damm-v1` (ConstantProduct pools)

Function I/O contract, ported from pinned
`MeteoraAg/damm-v1-sdk@5386170f55d32deed0b4a128a36fd6a34d339610`:

| Function | Inputs | Outputs / invariants | Reference |
|---|---|---|---|
| `decode_pool` | raw `Pool` bytes (875+), owner checked by caller | mints, vaults, vault-LP accounts, fees, activation, partner fee, curve tag at offset 874 | `programs/dynamic-amm/src/state.rs`; IDL `Pool` |
| `decode_vault` | raw `Vault` bytes (1227) | `total_amount`, token_vault/mints, version/tracked supply, locked-profit tracker | `programs/dynamic-vault/src/state.rs` |
| `calculate_fee(amount, num, den)` | u128 amount/num/den | floor(amount*num/den), forced to 1 when a non-zero trade rounds to 0; 0 when num or amount is 0 | `PoolFees::calculate_fee` |
| `VaultState::amount_by_share / unmint_amount` | share/supply u64s, current_time | floor share conversions over unlocked (locked-profit-degraded) totals; overflow/zero-supply ⇒ reject | `Vault::get_amount_by_share`, `get_unmint_amount`, `LockedProfitTracker::calculate_locked_profit` |
| `constant_product_destination_out` | source, reserves (u128) | spl-token-swap fair-ceiling destination out; zero out ⇒ None | `spl-token-swap` `constant_product::swap` + `spl-math` `CheckedCeilDiv` (ported exactly) |
| `quote_exact_in` | pool, snapshot (pool+mints+vaults+LP/token accounts+LP mints), gross amount_in, direction | consumed == requested; `fee` = trade fee minus protocol cut; `protocol_fee` is a subset of the gross trade fee; fees denominated in the input mint; activation/disabled/stable/partner-fee/Token-2022 states reject | `dynamic-amm-quote::compute_quote` |
| `build_swap_instruction` | quote (digest-parity guarded), min_out, user ATAs | 15-account IDL `swap` (disc `[248,198,158,145,225,117,135,200]`, u64 in, u64 min_out); protocol fee account follows the input mint | IDL `swap`; `programs/dynamic-amm/src/instructions/swap.rs` |

Fail-closed scope limits, deliberately not guessed:

- `CurveType::Stable` pools decode but reject at quote/build time
  (stable + depeg math is a separate port with its own vectors).
- `PartnerInfo.fee_numerator != 0` pools reject: the pinned quote crate
  does not model partner fees, and the on-chain processor is not public
  in the pinned repo (interface stubs only).
- Token-2022-owned mints reject (classic SPL only): the pinned quote
  crate has no transfer-fee handling.

Verification: 9 unit tests including both-direction quotes against an
independent Python port of upstream `compute_quote`
(A->B 10,000 -> 22,164 with fee 20 / protocol 5; B->A 10,000 -> 4,408),
spl-token-swap's own published rounding vectors, locked-profit
degradation boundaries, and the IDL account order. Wired into the
mainnet `MultiDexRouter` (`apps/bot/src/router.rs`, 6 adapters) and the
scanner dex interning/classification (`DAMM-V1`); inventory *fetching*
for DAMM v1 pools (program-account scan) is a follow-up — classification
already accepts `dex="DAMM-V1"` rows and the DAMM v1 program id.

Remaining this stream: DLMM Pro, Raydium AMM v4 + Stable, LaunchLab,
DBC (+ Dynamic Vault support already landed inside this crate's vault
decoding), then Shadow soak -> funded Devnet proof -> Canary.

## Addendum 2026-12-22 (later): Devnet measurement + realized profit (current branch)

Operator request: continue, measure on Devnet, compute the profit.
All figures below were measured live from `api.devnet.solana.com`;
nothing is projected.

### Historical proof independently re-verified (closes V-008)

`getTransaction(finalized, jsonParsed)` from the operator machine:

- ATA tx `bzjJs2C8…z2Vm`: slot 530093146, `err: None`, fee 5,000,
  CU 32,830.
- Arb tx `7Xj8vPGn…CyuNA`: slot 530093245, `err: None`, fee 705,000,
  CU 127,260, instructions `[KLend borrow, DLMM, DLMM, KLend repay]`,
  wallet WSOL ATA delta +3,663,935, lamport delta −705,000.
  Realized net = **+2,958,935 lamports**, matching the 2026-12-06
  report exactly. Evidence class: `VERIFIED_ON_CHAIN`.

### Broad scanner measurement (bounded, workflow-identical env)

`scan_multi` on Devnet, `SCAN_INVENTORY_MODE=full`, 90s watch,
50 route candidates (report:
`devnet-measurement-20261222.json`, 1.7 MB):

- Discovered 31,513 pools (DLMM 13,016 / CLMM 2,432 / CPMM 16,065),
  202 loanable Kamino reserves, 50/50 routes exact-evaluated.
- **Positive candidates: 0.** 48x `no_positive_size_after_modeled_costs`,
  2x `quote_rejected` (stale snapshot).
- Best route economics (WSOL loan): gross −12 raw at the optimal
  15-unit size; modeled costs base 5,000 + priority 5,000,000 +
  tip 0 + flash 1 => net **−5,005,012 lamports** (at the Dec-era
  700,000 priority fee it would still be −705,012). The Dec-2026
  DLMM pair pools exist in inventory but rank outside the first-50
  candidate sample, so the broad pass cannot see the known edge.
- Every evaluated route's `profit_after_modeled_costs` was
  recomputed from the report's own fee fields; the ledger is
  internally consistent (gross − base − priority − tip − flash).

### Targeted measurement on the known pair (current branch)

Single-loop bot run, `SOLANA_CLUSTER=devnet`, Shadow, loop =
Kamino reserve `5jKCbP…` (WSOL) -> `BnWJAj…` (DLMM) ->
`FKdFgM…` (DLMM):

- `profitable plan simulated (no submission)`: loan 8,192 raw,
  gross +1,831,966, modeled net **+1,826,966 lamports**
  (CU 127,483, candidates evaluated 30).

### One bounded Canary devnet submission (fresh realized proof)

Same loop, `APP_MODE=canary`, `CONFIG_PROFILE=canary`,
`SIGNER_BACKEND=file` (devnet keypair `2Cby3xFT…`, funded
4.9976 SOL), Jito off, priority-fee cap 700,000, kill-switch clear:

- Submitted tx
  `2pKTr7jLcPChrbevif8s8ipK5Nyan5UT6TQbjcXpWCWMAWUAeh6AgbhgGsjP5GvVS215fFz6vMTzcgWtLYeBQAmr`
  (engine modeled net +1,996,516 at loan 8,951).
- Independent on-chain recomputation: slot 535869038, `err: None`,
  finalized; fee 5,000; CU 127,488; wallet WSOL ATA +2,001,517;
  wallet lamports −5,000; **realized net +1,996,517 lamports**
  (modeled-vs-realized deviation: 1 lamport). Token zero-sum
  identity holds across all five touched token accounts.
- This is a Devnet-only proof on the current branch (with the
  O-001 single-attempt dispatch and the DAMM v1 wiring included in
  the same binary). It does not authorize Mainnet anything:
  Mainnet still needs the >=7d Shadow soak and the human gate.

### Next adapter queue (sources pinned, not yet ported)

- DLMM Pro: `MeteoraAg/dlmm-pro-sdk@908b1d8c46c26b86b0b42ad3ce2a6db787a238a8`
  — `commons/src/{quote.rs,state.rs,tick_array.rs,base_fee.rs,token_2022.rs,remaining_accounts.rs,math/*}`;
  swap contract per `DLMM-PRO-SWAP-INSTRUCTION-CONTRACT.md`
  (17 fixed accounts + remaining-account slices; full-consumption
  required). This is a Raydium-CLMM-scale port (tick walk + dynamic
  fees + limit orders); do not rush it ahead of correctness.
- Then Raydium AMM v4 + Stable, LaunchLab, DBC, and DAMM v1
  completion (Stable curve, partner-fee on-chain treatment,
  inventory fetch).

## Addendum 2026-12-22 (later still): DLMM Pro adapter landed

Function I/O contract, ported from pinned
`MeteoraAg/dlmm-pro-sdk@908b1d8c46c26b86b0b42ad3ce2a6db787a238a8`
(`dlmm-pro-commons` 0.1.1). Local port (Anchor 1.0.2 / Solana 3-4.x
conflicts with this workspace's Solana 2.x stack); only `ruint`
is reused for wide math.

| Function | Inputs | Outputs / invariants | Reference |
|---|---|---|---|
| `decode_pool` | raw Pool bytes (>=648), owner/disc checked | header fields at IDL offsets; LiquidityMining tail (352 B) skipped, ActivationAccess tail (128 B) decoded when flags set | IDL `Pool`; `commons/src/parse.rs` |
| `decode_tick_array` | raw TickArray bytes, pool mining flag | ticks at 160 B stride (192 B with rewards, base view used) | IDL `TickArray`; `Tick` layout in `state.rs` |
| `decode_bitmap_extension` | >=808 B | positive/negative `[u64;8]x6` bitmaps | IDL `TickArrayBitmapExtension` |
| `get_sqrt_price_from_tick_id` / `tick_id_from_sqrt_price` | tick i32 / Q64.64 sqrt | upstream constants (mechanically diffed against pinned source: all 37 tick constants identical in order) | `commons/src/math/tick_math.rs` |
| `get_delta_amount_x/y`, `get_next_sqrt_price_from_input` | sqrt bounds, liquidity, amount, rounding | U320/U256 intermediates, upstream rounding (X-up / Y-down) | `commons/src/math/curve_math.rs` |
| `get_excluded/included_fee_amount`, `calculate_shared_amounts`, `split_fees` | fee numerator / shares | ceil fee charging, floor splits, zero-share protocol-takes-all branch | `fee_sharing_math.rs` |
| `base_fee_numerator` | cfg bytes, current point, prices | Fixed / TimeLinear / TimeExp / MarketCapLinear / MarketCapExp schedulers incl. Q64.64 `pow` | `commons/src/base_fee.rs` + `math/base_fee_math.rs` |
| `update_dynamic_fee_pre_swap` | pool + cloned VariableFee, timestamp | reference reset/decay (1h age, filter/decay regimes) + volatility accumulator cap | `commons/src/extensions.rs` |
| `next_non_zero_index` | bitmaps, extension, direction | internal <-> extension traversal incl. boundary-resume cases (upstream tests ported as vectors) | `extensions.rs` bitmap impls |
| `quote_exact_in` | pool, tick arrays in traversal order, gross input, direction, clock | full consumption required (`amount_left == 0` else reject); transfer fees excluded both sides; mm/lo/protocol/host/partner buckets conserve the trading fee; fees_on_input per collect_fee_mode | `commons/src/quote.rs` |
| `build_swap_instruction` | quote (digest parity), min_out, user ATAs | 17 fixed IDL accounts + tick arrays as remaining accounts (no hook slices: hook mints reject at quote); bitmap slot falls back to program id when uninitialized (Anchor optional semantics) | IDL `swap`; `DLMM-PRO-SWAP-INSTRUCTION-CONTRACT.md` |

Fail-closed limits: active transfer-hook mints reject (hook
remaining-account resolution not implemented); permanent-delegate /
non-transferable / pausable / scaled-ui mints reject; activation
gates evaluated with unknown swapper (whitelist never assumed);
quotes with leftover input reject.

Verification: 10 unit tests — tick-math roundtrips and bounds,
upstream `tick_arrays_for_tick_ids` bitmap vectors, fee-period
decay, shared-amount gross-up, both-direction fixture quotes
against an independent from-spec Python port (10,000 in ->
9,974 out; gross fee 25 = mm 23 + protocol 2; identical both
directions at price 1.0), over-range rejection, and the 18-account
instruction layout. Wired into mainnet `MultiDexRouter`
(7 adapters) and scanner `DLMM-Pro` classification/interning.
Inventory fetching for DLMM Pro pools remains a follow-up.

Remaining this stream: Raydium AMM v4 + Stable, LaunchLab, DBC,
DAMM v1 completion (Stable curve, partner-fee on-chain treatment,
inventory fetch), DLMM Pro inventory fetch, then Shadow soak ->
Canary.

## Addendum 2026-12-22 (later still): Raydium AMM v4 adapter landed

Function I/O contract, ported from pinned `raydium-io/raydium-amm`
master (`program/src/{state,processor,math,instruction}.rs`, retrieved
2026-12-22) + knowledge errata (88/12 split, no fund share).

| Function | Inputs | Outputs / invariants | Reference |
|---|---|---|---|
| `decode_amm_info` | raw 752 B `AmmInfo` (exact size, status != 0) | fees (swap @176/184, pnl @160/168), need_take_pnl @192/200, open_time @224, vaults @336/368, mints @400/432; invalid fee fractions reject | `state.rs` `AmmInfo`/`Fees::validate` |
| `load_quote_context` | snapshot view | reserves = vault amount - need_take_pnl (checked_sub); classic SPL mints/vaults only; swap_permission status gate (1/6, or 7 past open_time) | `calc_total_without_take_pnl_no_orderbook`; `AmmStatus::swap_permission` |
| `quote_exact_in` | gross amount_in, direction | fee_gross = ceil(in*swap_num/swap_den); after = in - fee; out = floor(out_res * after / (in_res + after)); protocol = floor(fee_gross * pnl_num/pnl_den) diagnostic; reserves net of PnL | `process_swap_base_in_v2`; `swap_token_amount_base_in` |
| `build_swap_instruction` | quote (digest parity), min_out, user ATAs | tag 16 + u64 in + u64 min_out; 8 accounts (token, amm, authority, coin vault, pc vault, user in/out, user signer); authority bump must equal `amm.nonce` | `instruction.rs::swap_base_in_v2` |

Verification: 6 unit tests incl. both-direction quotes against an
independent Python port (coin reserve 990,000 / pc 1,980,000 after PnL:
10,000 in -> 19,750 out coin->pc; 4,962 pc->coin; gross fee 25 =
protocol 3 + LP 22), size/status rejections, V2 layout byte checks.
Wired into mainnet `MultiDexRouter` (8 adapters) and scanner
`Raydium-AMMv4` classification. Remaining: Raydium Stable, LaunchLab,
DBC, DAMM v1 completion, inventory fetch for the new venues, then
Shadow soak -> Canary.

## Addendum 2026-12-22 (later still): Mainnet read-only measurement

Bounded `scan_multi` run on mainnet-beta (targeted inventory mode,
90s+120s watch window, 200 route candidates, simulation off, no
signing). Report: `mainnet-measurement-20261222.json` (5.76 MB).

- Universe: 10,655 pools (DLMM 4,999 / DAMM v2 3,000 / CLMM 2,000 /
  CPMM 656), 240 Kamino loanable reserves across 126 mints.
- Routes: 200 candidates exact-evaluated (197 unique).
  Hops: 188x 3-hop, 12x 2-hop. Dominant paths:
  DLMM->DLMM->DLMM (48), CLMM->DLMM->DLMM (45),
  CLMM->CLMM->DLMM (21), DLMM->DLMM->CLMM (18),
  DLMM->CLMM->DLMM (17); DAMM v2 appears in 9 paths.
  Loan mints: WSOL 40, USDC 30, USDT-class 20, SOL LSTs ~57,
  others long-tail.
- Profit: **0 positive candidates.** Outcomes:
  `no_positive_size_after_modeled_costs` 119,
  `quote_rejected` 78, `marginal_spread_rejected` 3.
  Best modeled route (loan mint `cbbtcf…`, DLMM->CLMM->CLMM):
  loan 13 raw, gross -3, flash fee 1, base 5,000, priority 6,
  net **-4 raw** in loan-mint units. Best WSOL/USDC routes sit at
  net -289 raw (gross -3, flash 1, priority 0 in the configured
  caps used for this pass). No route clears the 10,000-lamport
  floor; the marginal first 50 by liquidity rank are not the
  profitable tail, consistent with prior bot.log funnels.
- Rejections are fail-closed by design, not faults: DLMM pools
  with no bin array inside take-range 16 (32 routes across 8
  pools), snapshot stale/drift retries (10), marginal-spread
  optimizer rejects (13), one Kamino WSOL-valuation miss
  (route rejected `UnknownFeeInput`-style, L-002).
- Terminal hygiene: scan exited 0 with zero panic/fatal/ERROR-level
  lines (case-sensitive check); AMM v4 clippy findings found during
  this session (redundant parens, unused bindings/fields, test
  helper arity) were fixed and re-verified (`-D warnings` clean).
  Workspace suite after the AMM v4 wiring: **1047 passed, 0 failed**.

### Why Devnet showed positives but Mainnet did not (2026-12-22 follow-up)

- Deep analysis of the measurement above: **gross-positive routes =
  0 of 200** (best gross -2 raw at loan 8,192). The cycles lose
  money before network costs, i.e. fee-free marginal products do
  not cover embedded DEX fees + flash fee on the sampled routes.
  Devnet positives differ because devnet pools are synthetic:
  seeded with arbitrary/uncontested price ratios and no competing
  arbitrageurs, so same-pair dislocations (the verified
  DLMM<->DLMM loop) persist on-chain. Mainnet majors are arbed
  within slots, so liquidity-ranked samples are efficiently priced.
- Discovery-ordering fixes landed in `scan_multi/candidates.rs`:
  graph adjacency is now built in descending executable-liquidity
  rank (deterministic, venue-grouping independent), and two-hop
  cycles are enumerated before deeper DFS paths within each
  reserve budget — the previous pure-DFS order could spend a
  reserve's budget on deep branches through early pools before
  direct return edges (the Devnet winner's structure) were seen.
- A wider re-measurement (500 candidates, 64 cycles/reserve,
  bin-array take 32, 180s watch) was launched with the fixed
  binary; results appended when it completes. Expectation is set
  honestly: if gross-positive remains near zero at scale, that is
  a market-efficiency measurement, not a code defect — the
  pipeline's job is to surface the rare dislocated cycle when it
  appears, which the verified Devnet execution proves it can.

## Addendum 2026-12-22 (later still): Raydium Stable adapter landed

No public program source and no Anchor IDL exist for Stable; the
layouts and calculator were taken from the official SDK
(`raydium-sdk-V2@50aba7c43ae9136e1dda3e71281c15f1a6d62555`,
`src/raydium/liquidity/{layout,stable,instruction}.ts`) and verified
byte-for-byte against the live mainnet USDT/USDC pool `2EXiumdi…`:

- `AmmInfo` is exactly 1232 bytes; fee words at 160..216 decode to the
  documented live values (min-separate 4/10000, trade 0/10000,
  pnl 12/100, swap 2/10000); `need_take_pnl_*` at 224/232;
  `model_data_key` at 528 (`CDSr3ssL…`).
- `ModelDataInfo` is 1,200,032 bytes: account_type 2, status 1,
  multiplier 10,000,000, valid_data_count 49,999; first 5,000
  elements strictly x-ascending (full-table sort asserted in tests
  for fixtures; live spot-check confirmed ordering).

| Function | Inputs | Outputs / invariants | Reference |
|---|---|---|---|
| `decode_amm_info` | raw 1232 B | fees, PnL counters, open time, vaults/mints, model key; account_type 0 and status != 0 required; invalid fee fractions reject | SDK `liquidityStateV5Layout` |
| `decode_model_data` | raw model account | multiplier > 0, 1..=50,000 valid elements, sort order x asc / y desc / price asc enforced | SDK `modelDataInfoLayout` |
| `get_ratio` | reserves, table | interpolated scale ratio (single-point or bracket formula, U256), outside range rejects | SDK `getRatio` ported to integers |
| `data_by_x` / `data_by_y` | table coordinate +/- delta | endpoint price + new coordinate; `less_trade` far-endpoint semantics preserved | SDK `getDataByX/Y` |
| `quote_exact_in` | gross input, direction | fee_gross = ceil(in * 2/10000) on input; curve via ratio/table conversions; protocol = floor(fee * 12/100) diagnostic; reserves net of PnL; classic SPL only | SDK `getDyByDxBaseIn`/`getDxByDyBaseIn` + AMM-lineage fee-on-input |
| `build_swap_instruction` | quote (digest parity), min_out | tag 9, 9-account post-2026-06-22 layout, authority bump must equal `amm.nonce` | SDK legacy builder (18-acct) superseded by upgrade docs (9-acct) |

Classification: `UNVERIFIED_INTEGER` for quote rounding (JS-number SDK
formulas ported with floor divisions; on-chain integer rounding is
not public). The mandatory simulation gate remains the protection;
a live simulation differential against `2EXiumdi…` is the follow-up
validation. Fixture vectors: coin->pc 10,000 -> 9,998 and
pc->coin 10,000 -> 4,284 on the synthetic 5-point table (SDK-faithful
branches, hand-verified). Wired into mainnet `MultiDexRouter`
(9 adapters) and scanner `Raydium-Stable` classification; mechanism
reported `Unknown` (lookup-table curve has no rational segment
model, so analytic sizing stays fail-closed and exact quotes size).

Remaining this stream: LaunchLab, DBC, DAMM v1 completion (Stable
curve, partner-fee on-chain treatment), inventory fetch for
DLMM Pro / DAMM v1 / AMM v4 / Stable pools, Shadow soak -> Canary.

## Addendum 2026-12-22 (senior HFT review): values, I/O, hot path vs on/off-chain

Operator request: re-review every value/input/output against the
knowledge trees + online sources, separate hot-path from on-chain
and off-chain concerns, recalculate the algorithm end to end.

### Online cross-check (Solana MCP RAG, 2026-12-22)

- V1 priority fee is an absolute total in lamports in the message
  config (no per-CU multiplication at send time); unset
  `computeUnitLimit` budgets **zero** CU and fails; max 1,400,000 CU;
  `loadedAccountsDataSizeLimit` likewise defaults to zero;
  ComputeBudget instructions are successful no-ops in v1 and must be
  stripped. Code matches: `arb-tx` rejects CU=0 or >1.4M, loaded=0,
  size >4096, >64 inline addresses, and carries no ComputeBudget
  instructions (resources live in the V1 message config).
- Jito bundles carry at most 5 transactions, executed atomically in
  order, with a separate tip transfer inside the bundle; base64 wire
  is the recommended encoding (our submitter already sends base64
  with `maxRetries=0` on skip-preflight).
- `simulateTransaction` with `sigVerify=false` + `replaceRecentBlockhash`
  is the standard unsigned preflight; our seal->simulate->reprice->
  re-simulate loop follows it (`simulate_v1_wire`).

### Fee ledger recomputation (independent Python)

- Priority conversion `ceil(CU * microL_per_CU / 1e6)`: CU=127,488 at
  1k/10k/100k/1M microL-per-CU -> 128 / 1,275 / 12,749 / 127,488
  lamports. Nearest-rank percentile (`ceil(p*n/10000)`, min rank 1)
  verified on an 8-sample set (p25->500, p50->5,000, p75->50,000).
  Code (`arb-executor::priority_fee`) matches exactly; empty samples
  fall back to the configured CU-price total, non-empty zero
  percentiles stay authoritative-zero (by design, documented).
- Devnet realized tx `2pKTr7jL…`: WSOL zero-sum holds
  (+8,951 +2,001,517 -2,010,468 = 0); realized net
  +2,001,517 - 5,000 = **+1,996,517** vs modeled +1,996,516
  (deviation 1 lamport; CU 127,488 actual vs 127,483 probed).
  Historical tx recomputes to +2,958,935 exactly.
- Single-bin warm-start formula (catalog S9) verified against brute
  force: optimum 94,076,777 (formula) vs ~94,077,001 (1k-grid brute),
  identical profit 4,414,598 on the synthetic CPMM->single-bin case.
- `evaluate_loop` (arb-strategy) matches the one-subtraction ledger:
  `net = (final_out - total_repayment) - external_costs_converted`
  with DEX/transfer fees recorded as diagnostics only, flash terms
  validated (`principal == loan`, mint match) before quoting.

### Hot path vs off-chain vs on-chain (measured)

- Off-chain discovery (WS ingestion -> same-slot snapshot -> dirty
  loops -> Bellman/DFS candidates -> marginal screen -> exact quotes
  -> analytical sizing -> risk gate) is where all rejections happen;
  nothing in the transaction encodes discovery. On-chain, Kamino
  enforces repay-or-revert; the composer only owes exact repayment
  (principal + U68F60 fee, parity-verified V-007) and the borrow
  index recomputed from the final instruction vector (tested for
  tip and multi-hop orderings).
- Compute latency is not the bottleneck: scan2 heartbeats show
  re-evaluation compute p50 ~1.6-1.8 ms.
  Mark-to-evaluated latency p50 ~255-334 s during initial
  materialization is queueing/hydration backlog (dependency rounds,
  batch HTTP hydration, subscription caps in the measurement env),
  not quote math. Production soak must watch this metric steady-state,
  not at startup.
- Scan2 was stopped manually after its slot/account notification
  counters froze at slot 484620515 with shards still marked healthy
  (provider stream stall; the ingestion layer does report
  `slotSubscribe stream ended` into session rebuild, but the scanner
  watch loop has no slot-age timeout of its own — follow-up:
  add a frozen-slot watchdog to the scanner watch phase). Partial
  results (431 unique routes evaluated before the stall):
  `marginal_spread_rejected` 128 (up from 3 — the new ordering +
  2-hop-first enumeration feeds the marginal screen far more
  candidates), `quote_rejected` 185,
  `no_positive_size_after_modeled_costs` 118, and **2 gross-positive
  routes** (gross +3 raw at loan 13,438, net -3,791 after costs) —
  the discovery fix surfaces micro-dislocations, but none clears
  modeled costs on mainnet in this window. Bin-array take=32 did not
  revive the 8 inactive DLMM pools (their active bins sit outside
  even that range; fail-closed is correct).

Workspace suite after Stable + discovery changes: **1054 passed,
0 failed**; fmt clean; clippy clean for the new crates.

## Addendum 2026-12-22 (opportunity trace): unified rejection taxonomy

Operator request: trace opportunities end-to-end, find why they are
rejected and why the math comes out negative, and unify the
explanation vocabulary and the route paths.

### The fragmentation found (before)

Three vocabularies described the same events: typed
`RiskRejection` variants in the bot engine, substring codes in the
scanner (`quote_rejection_reason`: `token_transfer_hook`,
`marginal_spread`, `unclassified`, ...), and report status strings
(`no_positive_size_after_modeled_costs`, `quote_rejected`, ...).

### The unification (landed)

- `arb-errors` now owns the canonical taxonomy: `RejectionStage`
  (discovery, marginal_screen, snapshot_state, quote, sizing,
  economics, risk, simulation, submission),
  `ClassifiedRejection { stage, code, detail }`,
  `RiskRejection::stage()/canonical_code()/classify()` (total over
  all 24 variants), and `classify_rejection_text()` porting the
  scanner substring rules (same codes preserved) plus new rules for
  bin-array coverage, missing initialized ticks, Kamino valuation
  misses, marginal flash-fee coverage, and no-positive-size outcomes.
- The scanner's `quote_rejection_reason` is now a thin delegate to
  the canonical classifier (historical `Option` contract and tests
  preserved), and quote-rejected evaluations emit both
  `rejection_code` and the new `rejection_stage` in their JSON.
  Detail text is never reworded; unknown text stays `unclassified`.
- Tests: 2 new arb-errors tests (15-row classifier table covering
  every stage + typed-mapping totality); bot suite green (272 tests
  across arb-errors + bot binaries), clippy `-D warnings` clean for
  arb-errors.

### Unified trace of both mainnet measurements (canonical stages)

Scan1 (200 candidates, report JSON), final outcomes by stage:
economics 120 (`no_positive_size_after_modeled_costs` 119,
`kamino_price_unavailable` 1), quote 33
(`insufficient_bin_array_coverage` 32, `no_initialized_tick_in_range`
1), sizing 24 (`no_feasible_loan_amount`), marginal_screen 13
(`marginal_spread` 10 + `flash_fee_not_covered…` 3),
snapshot_state 10 (stale 7, drift 3).
Of the 119 routes that reached exact pricing, **gross-positive = 0**
(max gross -2 raw, median -5 raw).

Scan2 (500 candidates, new ordering, partial log — 431 unique routes
before the feed stall): marginal_screen 144
(`flash_fee_not_covered_by_marginal_prices` 128, `marginal_spread`
16), economics 130 (`no_positive_size…` 118,
`kamino_price_unavailable` 12), quote 95
(`insufficient_bin_array_coverage` 91, tick 1, unclassified 3),
sizing 33, snapshot_state 29 (stale 26, drift 3).
Gross-positive: **2 routes** (+3 raw at loan 13,438; net still
-3,791 after modeled costs).

### Why the math comes out negative (ranked root causes)

1. **Efficient marginal pricing (dominant).** For ~1/3 of sampled
   cycles the fee-free marginal product does not even cover the
   flash fee (`flash_fee_not_covered…` 128 in scan2). The pools are
   arbed to within a few raw units; there is no spread to harvest.
2. **Embedded DEX fees finish the job.** Among priced routes the
   median gross is -5 raw: whatever sub-unit edge exists is smaller
   than the summed per-leg fees (leg fields in the report are in
   leg-mint units and already inside `amount_out`; the ledger
   correctly does not subtract them twice — gross is already
   post-DEX-fee, pre-flash/network).
3. **Integer rounding at tiny optima.** The optimizer's best sizes
   collapse to 13-16 raw units on the least-negative routes
   (edge_bps -1875..-2500): at those sizes one-unit rounding per leg
   dominates any residual edge, and larger sizes only add price
   impact. This is the sizing math working correctly, not a bug.
4. **Dead inventory.** 91 quote rejections are DLMM pools whose
   active bin arrays sit outside even a 32-array take window —
   the targeted inventory carries inactive pools; fail-closed
   quoting is correct, the fix is inventory hygiene/activation
   filtering upstream, not quote math.
5. **Transient state.** 29 snapshot-state rejections (stale/drift)
   and 12 Kamino valuation misses during the startup hydration
   window; these routes re-enter via dirty-loop re-evaluation in
   steady state and are measurement-window artifacts, not
   permanent exclusions.

Bottom line: no code defect was found in the rejection path — every
stage rejects for a stated, now-unified reason, and the negative
outputs reproduce from first principles (marginal product <= 1
after fees). The remaining lever for mainnet positives is
candidate quality (fresher/dislocated pools, longer watches,
2-hop-first sampling now landed), not accounting fixes.

Follow-up landed same session: tiered candidate merge in
`scan_multi/candidates.rs` (positive-rank cycles first, rank-0
dormant cycles only fill leftover budget — dead DLMM pools are
61% of the targeted DLMM inventory by count and consumed 91 quote
evaluations in scan2) and a hard wall-clock cap (`deadline + 300s`)
on the scanner watch drain phase after scan2's provider stream
froze at a fixed slot with healthy-looking shards. Bot suite after
these changes: 268 passed across bot binaries; arb-errors clippy
clean.

## Addendum 2026-12-22 (later still): Jito path unification, lamport numeraire, DEFI-MAIN re-review

### DEFI-MAIN re-review (main-knowledge CODE-COMPARISON-2026-12-15)

The 2026-12-15 comparison's gaps G1-G4 are verified already landed
(ProtocolQuote derivation helpers with checked semantics, Raydium
transfer-fee explicit rejection, CLMM fee_rate checked_add,
priority-fee checked_mul). Its C1-C11 verdicts still hold; the
NOT-IMPLEMENTED-BY-DESIGN rows for DAMM v1 and DLMM Pro are now
implemented (prior addenda), leaving DBC and LaunchLab as the
remaining by-design gaps, plus exact-out (not needed by the
exact-in arbitrage path). The detailed CALCULATION_DEFI_AUDIT
(2026-12-14) verdicts (MATCH across DLMM delegation, CPMM, CLMM,
DAMM v2, Kamino; no f64 in decisions) were re-confirmed against
current code while landing the changes below.

### Fast functions + dead code (this pass)

- Stable quote math no longer materializes per-quote vectors:
  `bracket_search` probes the model table through an accessor
  (ratios/x/y computed on the fly, O(log n) probes, zero allocation
  vs up to 3 x 50,000-element Vec allocations per quote before).
  `ratios_as_u64`/`target_as_u64` helpers deleted;
  `elem_ratio_x_over_y` is now infallible U256 with x/y>0 enforced
  at decode.
- DLMM Pro `pow_q64`: removed the dead bit-tracking variable from
  the exponent loop (loop body unchanged otherwise).

### Single accounting currency: lamports

- Canonical conversion `convert_loan_raw_to_lamports` (floor toward
  -inf: gains round down, losses away from zero; None = unknown,
  never zero) plus `ArbPlan::net/gross_profit_lamports` and the
  `MultiHopArbPlan` equivalents. Quote/sizing math stays in raw
  mint units (correct); all cross-route ranking, thresholds, and
  reporting now denominate in lamports.
- Scanner evaluations emit `profit_lamports`,
  `gross_profit_lamports`, and `accounting_currency: "lamports"`
  (null when no valuation ratio exists), threaded through both
  report-item builders in `run.rs`. The pre-unification scan3
  binary predates the field; next measurements carry it.

### Jito execution path unification (maximize bundle benefit)

Online contract re-verified (docs.jito.wtf, 2026-12-22): bundles
<=5 txs atomic in-slot; auction ranks by tip/CU efficiency at 50ms
ticks; tip inside the strategy tx (never standalone) protects the
tip on failure and uncle-bandit exposure; `jitodontfront` account
first-in-bundle sandwich guard; regional Block Engine endpoints
with identical bundle ids deduped across regions; tip-floor
percentiles published at `bundles.jito.wtf/api/v1/bundles/tip_floor`.

Landed:
- **Parallel regional race** in `JitoBundleDispatcher`: primary +
  all fallbacks are submitted concurrently (detached threads,
  first success wins, identical bundle id deduped by Jito) instead
  of sequential failover burning a full 5s timeout per dead region.
  Per-endpoint 1s rate limiting and 429 cooldowns still apply.
  Test: slow primary (1.5s) vs instant fallback resolves in <1.2s
  with the fast region's bundle id.
- **Bundle->RPC same-signature fallback** in `Executor::execute`:
  on any bundle dispatch error, the identical signed wire is
  submitted via direct RPC (same signature cannot double-execute;
  the durable journal intent is recorded once, before dispatch).
  Test: failing dispatcher + mock submitter yields `Submitted`.
- Retained existing maximizers: in-tx tip transfer (never standalone,
  so a failed bundle pays no tip), market tip-floor clamping capped
  by the profit-share budget, dynamic profit-share tip convergence,
  anti-spam 1,000-lamport priority ceiling in bundle mode,
  `jitodontfront` guard support in the composer, BAM DBI routing
  for >1,232-byte V1 wires, inflight+landed bundle status tracking,
  and the pre-dispatch durable journal correlation
  (`after_bundle_dispatch`).

Verification: arb-executor + arb-strategy + arb-raydium-stable +
arb-errors + bot clippy `-D warnings` clean; targeted suites green
(arb-executor 55, arb-strategy 207, bot 268 across binaries this
session, arb-errors classifier tests included). Scan3 (tiered
discovery, pre-unification binary): bin-array rejects 32 -> 6,
2-hop routes 12 -> 136 of 200, first gross-positive priced route
(+405 raw at loan 687,616, CLMMx3; net still -5,559 after modeled
costs), watchdog terminated the run cleanly at exit 0.

## Addendum 2026-12-22 (later still): mainnet deduction audit vs live market + online research

Live pulls from this host (2026-12-22 ~14:27 UTC) matched against the
scan1/scan3 deduction models:

- **Jito tip floor (live):** landed-tips p50 = 0.000001 SOL
  (1,000 lamports = protocol minimum), p75 = 1,444 lamports,
  p95 = 141,736 lamports, p99 = 0.001 SOL; EMA p50 = 1,632 lamports.
  The bot poller previously read only p50; it now floors at
  `max(p50, p75)` (still capped by the profit-share budget in
  `clamp_tip_to_floor`), since p50 collapses to the protocol minimum
  in quiet windows and does not represent competitive clearing.
- **Priority fees (live getRecentPrioritizationFees):** writable
  WSOL p50=0 / p75=3,981 / p95=196,078 microL-per-CU (-> 0 / 508 /
  24,998 lamports at CU 127,488); USDC p75=5,000 (-> 638), p95=
  398,875 (-> 50,852). Online docs confirm this endpoint returns
  per-slot *floor* fees (cheapest landed tx per account), not
  competitive fees. Our estimator (nearest-rank percentile, .env
  p90) therefore tracks the floor distribution: correct for
  ranking, optimistic for landing under congestion. Bundle mode
  mitigates structurally (tip decides inclusion; priority is
  anti-spam-capped at 1,000 lamports). Scan3 observed priority
  (p95 = 3,500 lamports cap-bound) is consistent with a quiet
  window, not a modeling bug.
- **Base fee:** Solana fee-structure docs confirm 5,000
  lamports/signature currently; the model charges exactly that per
  signature. MATCH.
- **Flash fee:** Kamino source (klend `calculate_flash_loan_fees`,
  Exclusive path, `flash_loan_fee_sf == u64::MAX` disabled sentinel)
  matches the adapter (U68F60, round-half-away, min 1 when SF>0,
  `BorrowTooSmall` at fee>=amount). Live WSOL reserves in scan3
  carry SF=11,529,215,046,068 (~1e-5 = 0.001%) or 0; the scanner's
  1-raw-unit charge at loan 210 is the on-chain minimum-fee floor,
  with `.env` MIN_FLASH_LOAN_FEE_SF one SF-step above the live
  value (conservative). MATCH.
- **Scan3 WSOL waterfall (only 5 of 69 priced routes):** identical
  CLMM->CLMM cycle, loan 210, gross -20, flash 1, base 5,000,
  priority 0/7/3,500, tip 0 (bundle disabled in measurement),
  net -5,020..-8,520. The fixed 5,000 base fee alone is 250x the
  gross edge; break-even on any future WSOL route needs gross >
  ~6,000 lamports before tip. Deductions are modeled correctly;
  the gap is opportunity size, not accounting.

No deduction-model code change was required beyond the tip-floor
percentile raise; config guidance recorded: keep
PRIORITY_FEE_PERCENTILE_BPS at p90 (already in .env) and treat
floor-percentile estimates as ranking inputs, not landing
guarantees, in direct-RPC mode.
