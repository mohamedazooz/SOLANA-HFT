# Meteora DLMM (`lb_clmm`) — calculation method audit

**Retrieval date:** 2026-12-08
**Pinned SDK:** `commons` @ `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1` ([`dlmm-sdk`](https://github.com/MeteoraAg/dlmm-sdk))
**Adapter:** `crates/arb-meteora-dlmm/src/lib.rs`
**Local `commons` checkout (Cargo git cache):**
`%USERPROFILE%\.cargo\git\checkouts\dlmm-sdk-b7e0ae9abf17c113\1532e54\`

---

## ملخص بالعربية

هذا المستند يراجع **منطق الحسابات** لبرنامج DLMM الكلاسيكي (`lb_clmm`) كما يُستخدم في SOLANA-HFT:

- **الاقتباس الرسمي (السعر/المبلغ/الرسوم)** لا يُعاد تنفيذه في المحول (adapter). المحول يمرّر حالة الحسابات من الـ snapshot إلى `commons::quote_exact_in` فقط، ثم يُحوّل النتيجة إلى `ProtocolQuote`.
- **الرسوم الديناميكية** (أساس + متغير مع سقف 10%)، **وضع تحصيل الرسوم** (`InputOnly` / `OnlyY`)، **تقسيم رسوم البروتوكول/صانع السوق/أوامر الحد**، و**رسوم نقل Token-2022** كلها داخل `commons` @ الدبوس أعلاه.
- **مساعدات العمق** (`bin_ladder_depth`, `depth_boundaries`, `bin_rate_and_input`) **ليست اقتباساً**: تتجاهل رسوم التداول ورسوم النقل وتُستخدم لتلميحات حجم المرشحين فقط؛ يجب إعادة الاقتباس عبر `quote_exact_in`.
- **حقول تشخيصية** (`execution_price_x64`, `price_impact_bps`) يحسبها المحول بأعداد صحيحة؛ لا تؤثر على قرار التنفيذ.
- **التحقق:** 35 اختباراً في `tests/fixtures.rs` + اختبارا المتجه التاريخي والـ same-slot؛ القيم الذهبية لـ Y→X بمبلغ `100_000`: `amount_out=68_323`, `fee=1_047`, `protocol_fee=0`.
- **مخاطر متبقية:** لا يوجد `simulateTransaction` مقابل البرنامج المنشور؛ اختلاف زمني في بايتات `lb_pair`؛ عمق بدون رسوم.

---

## Scope and boundaries

| Layer | Responsibility | Must not |
| --- | --- | --- |
| **`commons` (pinned git)** | Bin price ladder, per-bin fill, dynamic fees, collect-fee mode, limit-order layers, bin-array walk, transfer-fee include/exclude inside the swap quote | Be reimplemented in the adapter |
| **`arb-meteora-dlmm`** | Decode/validate accounts, build mint `Account` blobs, call `quote_exact_in`, map fees to `ProtocolQuote`, depth **hints**, swap ix build, provenance digests | Open RPC/WebSocket; local AMM math for `amount_out` |
| **`arb-math`** | `mul_div_floor` / `mul_div_ceil` for adapter-only diagnostics and depth helpers | Replace `commons` quote math |
| **Strategy / optimizer** | Candidate sizing using depth hints; **authoritative** validation via `quote_exact_in` | Treat `marginal_rate` or `absorbable_input` as executable without re-quote |

**Numeric policy:** Quote paths use `u64`/`u128` and Q64.64 fixed point. The DLMM adapter crate has **no `f32`/`f64`** in execution decisions (verified by repo search 2026-12-08).

**Products excluded:** DLMM Pro (ticks), DAMM v2 — different programs and formulas.

---

## End-to-end flow (exact-in quote)

```mermaid
flowchart TD
  subgraph ingest["Ingestion (outside adapter)"]
    WS["WebSocket account snapshots"]
    SV["SnapshotView + ClockContext"]
    WS --> SV
  end

  subgraph adapter_load["Adapter: load & validate"]
    DEC["decode LbPair, BinArrays, bitmap ext, mints"]
    ACT["validate owner, discriminator, extensions"]
    BA["get_bin_array_pubkeys_for_swap + hydrate HashMap"]
    SV --> DEC --> ACT --> BA
  end

  subgraph commons_quote["commons::quote_exact_in"]
    VSA["validate_swap_activation"]
    UR["lb_pair.update_references(unix_timestamp)"]
    FOI["fee_on_input(swap_for_y) from CollectFeeMode"]
    TFI["transfer_fee_excluded on input mint"]
    LOOP["While amount_left > 0: bin-array walk"]
    UVA["update_volatility_accumulator per filled bin"]
    BIN["swap_exact_in_quote_at_bin"]
    TFO["transfer_fee_excluded on gross output"]
    VSA --> UR --> FOI --> TFI --> LOOP
    LOOP --> UVA --> BIN --> LOOP
    LOOP --> TFO
  end

  subgraph adapter_map["Adapter: ProtocolQuote"]
    SPF["spot_price_x64 from active bin (optional)"]
    EP["execution_price_x64 = out*2^64/in"]
    PI["price_impact_bps vs spot"]
    NF["fee = gross_fee - protocol_fee"]
    TF["input/output_transfer_fee fields for ledger"]
    BA --> commons_quote
    commons_quote --> SPF --> EP --> PI --> NF --> TF
  end

  ingest --> adapter_load
```

**Call site (adapter delegates quote math):**

```1006:1016:crates/arb-meteora-dlmm/src/lib.rs
            match quote_exact_in(
                *pool,
                &state.lb_pair,
                amount_in,
                swap_for_y.0,
                bin_arrays,
                bitmap_ext.as_ref(),
                &clock,
                &state.mint_x,
                &state.mint_y,
            ) {
```

**Entry point (`commons`):**

```543:648:C:\Users\azoozz\.cargo\git\checkouts\dlmm-sdk-b7e0ae9abf17c113\1532e54\commons\src\quote.rs
pub fn quote_exact_in(
    lb_pair_pubkey: Pubkey,
    lb_pair: &LbPair,
    amount_in: u64,
    swap_for_y: bool,
    bin_arrays: HashMap<Pubkey, BinArray>,
    bitmap_extension: Option<&BinArrayBitmapExtension>,
    clock: &Clock,
    mint_x_account: &Account,
    mint_y_account: &Account,
) -> Result<SwapExactInQuote> {
    // ... update_references, transfer fee on input, bin walk, transfer fee on output ...
}
```

(Path shown is the machine-local Cargo checkout; in docs and indexes use tree prefix `commons/src/quote.rs` @ rev `1532e54`.)

---

## Formula and ownership table

Evidence class for SDK rows: `VERIFIED_IN_OFFICIAL_SDK` unless noted.

| Concern | Formula / behavior | SDK source (pin `1532e54`) | Implemented by |
| --- | --- | --- | --- |
| Bin price Q64.64 | `P = pow(ONE + (bin_step<<64)/10_000, bin_id)` | `math/price_math.rs`, `math/u64x64_math.rs` | **commons**; adapter uses `get_price_from_id` only for spot/depth when `bin.price==0` |
| Per-bin output (exact-in) | X→Y: `floor(price * in / 2^64)`; Y→X: `floor(in * 2^64 / price)` | `extensions/bin.rs` `get_amount_out` | **commons** |
| Per-bin input to drain bin | Ceiling on exact-in path | `get_amount_in` / fill helpers in `quote.rs` | **commons** |
| Base fee rate | `base_factor * bin_step * 10 * 10^power_factor` | `extensions/lb_pair.rs` `get_base_fee` | **commons** |
| Variable fee rate | `ceil(control * (vfa*bin_step)^2 / 10^11)` | `compute_variable_fee` | **commons** |
| Total fee rate | `min(base + variable, MAX_FEE_RATE)` | `get_total_fee` | **commons** |
| Fee on included amount | `ceil(amount * rate / FEE_PRECISION)` | `compute_fee_from_amount` | **commons** |
| Fee on excluded amount (“fee on top”) | `ceil(amount * rate / (FEE_PRECISION - rate))` | `compute_fee` | **commons** |
| Volatility reference decay | Filter/decay windows on `unix_timestamp` | `update_references` | **commons** (once per quote) |
| Volatility accumulator | `min(ref + abs(index_ref - active_id) * 10_000, max)` | `update_volatility_accumulator` | **commons** (per bin with liquidity) |
| Collect fee mode | `0 = InputOnly`; `1 = OnlyY` (fee on Y; X→Y fees on **output**) | `conversions/collect_fee_mode.rs`, `fee_on_input` | **commons**; adapter sets `fee_mint` via same `fee_on_input` |
| Protocol / LO / MM fee split | `split_fee` ceilings/floors | `quote.rs` lines 139–195 | **commons** |
| Input Token-2022 transfer fee | Exclude before swap walk | `token_2022.rs` via `calculate_transfer_fee_excluded_amount` | **commons** (inside quote) |
| Output Token-2022 transfer fee | Exclude after summing gross bin output | same | **commons** |
| Transfer fee **reporting** on `ProtocolQuote` | Compare gross `amount_in` / net `amount_out` to fee config | `calculate_transfer_fee_*` | **adapter** (ledger fields only) |
| Gross → non-protocol `fee` | `fee = sdk.fee - sdk.protocol_fee` | N/A | **adapter** `non_protocol_fee` |
| Spot price for impact | Active bin `price` or `get_price_from_id`; invert for Y→X | price helpers | **adapter** (diagnostic) |
| Execution price | `floor(amount_out * 2^64 / amount_in)` | N/A | **adapter** |
| Price impact bps | `abs(exec-spot)*10_000/spot` with half-up bias | N/A | **adapter** |
| Depth / absorbable input | Sum of per-bin `ceil` inputs to drain output side **without fees** | N/A | **adapter** `bin_rate_and_input`, `bin_ladder_*` — **hints only** |
| Bin-array discovery for subscribe | Bitmap + extension traversal | `get_bin_array_pubkeys_for_swap` | **commons** (adapter calls for discovery and quote hydration) |
| Swap instruction | `Swap` / `Swap2` account metas from quoted keys | `commons` client + adapter | **adapter** |

---

## CollectFeeMode (`InputOnly` vs `OnlyY`)

Pinned enum has **only two variants** (`commons/src/conversions/collect_fee_mode.rs`):

| `u8` | Mode | `fee_on_input(swap_for_y)` |
| --- | --- | --- |
| 0 | `InputOnly` | always `true` |
| 1 | `OnlyY` | `true` when selling Y for X (`swap_for_y == false`); `false` when X→Y (fee taken from **output** Y) |

```279:287:C:\Users\azoozz\.cargo\git\checkouts\dlmm-sdk-b7e0ae9abf17c113\1532e54\commons\src\extensions\lb_pair.rs
    fn fee_on_input(&self, swap_for_y: bool) -> bool {
        let Some(mode) = CollectFeeMode::try_from(self.parameters.collect_fee_mode).ok() else {
            return true;
        };
        match mode {
            CollectFeeMode::InputOnly => true,
            CollectFeeMode::OnlyY => !swap_for_y,
        }
    }
```

**Gap:** Invalid `collect_fee_mode` bytes fall through to **input-fee behavior** instead of rejecting (`fee_on_input` returns `true`). Adapter does not add a stricter check (parity with `commons`). See [`IMPLEMENTATION_GAP_ANALYSIS.md`](IMPLEMENTATION_GAP_ANALYSIS.md) item 4.

Per-bin fee application (`swap_exact_in_quote_at_bin`): fee on input uses `compute_fee_from_amount` then partial-bin `compute_fee`; fee on output uses `compute_fee_from_amount` on gross out then subtracts (`quote.rs` 198–262).

Fixture coverage: `dynamic_fees_cover_power_factor_decay_window_and_collect_only_y` in `tests/fixtures.rs`.

---

## Variable fee ceiling

```150:176:C:\Users\azoozz\.cargo\git\checkouts\dlmm-sdk-b7e0ae9abf17c113\1532e54\commons\src\extensions\lb_pair.rs
    fn compute_variable_fee(&self, volatility_accumulator: u32) -> Result<u128> {
        if self.parameters.variable_fee_control > 0 {
            // ...
            let scaled_v_fee = v_fee
                .checked_add(99_999_999_999)
                // ...
                .checked_div(100_000_000_000)
```

`get_total_fee` then caps `base + variable` at `MAX_FEE_RATE` (`100_000_000` = 10%). Volatility accumulator updates **per bin that has output**, after `update_references` once at quote start.

Fixture: `volatility_accumulator_raises_fee_monotonically_and_matches_sdk_formula`.

---

## Protocol fee split (not a second debit)

`split_fee` separates **protocol** share from the gross **trading** fee using MM vs limit-order participation (`quote.rs` 139–195). The quote returns:

- `fee` — gross trading fee (sum over bins)
- `protocol_fee` — protocol portion (subset of gross)

`amount_out` is already net of trading fee and output transfer fee; **protocol_fee is not subtracted again** from `amount_out`.

Adapter mapping:

```1093:1109:crates/arb-meteora-dlmm/src/lib.rs
        // commons::quote_exact_in returns the gross trading fee and its
        // protocol subset. The shared quote contract stores only the
        // non-protocol portion here.
        let non_protocol_fee = non_protocol_fee(quote.fee, quote.protocol_fee)?;
        // ...
            fee: non_protocol_fee,
            protocol_fee: quote.protocol_fee,
```

**Host / referral fee:** not modeled in `quote_exact_in`; swap ix uses program id as absent host. Test: `golden_quote_matches_pinned_commons_without_host_or_composition_deduction`.

---

## Token-2022 transfer fees

**Inside quote (`commons`):**

1. `amount_left = transfer_fee_excluded(input_mint, amount_in, epoch)` before the walk.
2. `amount_out = transfer_fee_excluded(output_mint, sum_gross_out, epoch)` before return.

**Adapter reporting** (for profit ledger, does not change `amount_out`):

```1077:1087:crates/arb-meteora-dlmm/src/lib.rs
        let input_transfer_fee =
            calculate_transfer_fee_excluded_amount(input_mint_account, amount_in, view.clock.epoch)
                // ...
        let output_transfer_fee = calculate_transfer_fee_included_amount(
            output_mint_account,
            quote.amount_out,
            view.clock.epoch,
        )
```

Hooks and unsupported mint extensions → reject before quote (`lib.rs` extension checks). Fixtures: `token_2022_transfer_fees_on_the_y_side_apply_to_input_and_output`, `token_2022_transfer_fees_are_applied_on_both_legs`.

---

## Non-quote math (adapter only)

These fields **must not** drive execution or sizing without `quote_exact_in`.

### `bin_rate_and_input` (depth hints)

```846:868:crates/arb-meteora-dlmm/src/lib.rs
/// Swap and transfer fees are excluded (upper bound of the realized rate).
fn bin_rate_and_input(
    swap_for_y: bool,
    out_amount: u64,
    price: u128,
) -> Option<((u128, u128), u128)> {
```

- Uses **ceiling** input to fully consume bin output at fixed Q64.64 price — upper bound on absorbable input.
- Documented on `bin_ladder_depth` (lines 575–584).

### `execution_price_x64`

```1040:1045:crates/arb-meteora-dlmm/src/lib.rs
        let execution_price_x64 = arb_math::mul_div_floor(
            u128::from(quote.amount_out),
            1u128 << 64,
            u128::from(amount_in),
        )
```

Effective average price for the **full** quoted trade (after all fees in `amount_out` / gross `amount_in`).

### `price_impact_bps`

Compares `execution_price_x64` to **spot** from active bin (`spot_price_x64`), with Y→X inversion via `mul_div_floor(2^64, 2^64, price)`. Diagnostic only (`ProtocolQuote` docs in `arb-protocol-interface`).

### `bin_ladder_depth` / `depth_boundaries`

Walk loaded bin arrays in swap direction; same gap-skipping intent as commons walk, but **no fee simulation**. `absorbable_input` = cumulative ceiling input through last bin in walk. `marginal_rate` = first bin’s `(num, den)` rate pair.

`end_bin` on `ProtocolQuote` is always `None` (gap analysis item 2).

---

## `ProtocolQuote` mapping summary

| Field | Source |
| --- | --- |
| `amount_out` | `commons` net after output transfer fee |
| `consumed_input` | caller’s gross `amount_in` |
| `fee` / `protocol_fee` | split from `commons` gross fee |
| `fee_mint` | input or output mint per `fee_on_input` |
| `input_transfer_fee` / `output_transfer_fee` | adapter transfer-fee helpers |
| `execution_price_x64` / `price_impact_bps` | adapter integers |
| `traversed_aux_accounts` | `traversed_bin_array_keys_for_input` (hint path; may differ from minimal commons path in edge cases — re-quote authoritative) |
| `required_accounts` | pool, reserves, oracle, mints, loaded bin arrays |
| `provenance` | digests at quote time |

---

## Validation evidence

### Commands (2026-12-08, Windows)

```text
cargo test -p arb-meteora-dlmm   → ok (35 + 2 integration tests + doctest)
cargo fmt --all -- --check       → ok
```

### Golden vector: Y→X `amount_in = 100_000`

| Field | Value |
| --- | --- |
| Pool | `EtAdVRLFH22rjWh3mcUasKFF27WtHhsaCvK27tPFFWig` |
| `amount_out` | `68_323` |
| `fee` (gross trading) | `1_047` |
| `protocol_fee` | `0` |

Sources:

- `crates/arb-meteora-dlmm/tests/fixtures/same_slot_etad/manifest.json` (`quote_case.commons_quote_exact_in`)
- `crates/arb-meteora-dlmm/tests/sdk_historical_vector.rs` — `sdk_historical_mainnet_bytes_commons_quotes_adapter_rejects_clock_behind_pair`. `commons` still returns the recorded quote. The adapter rejects the fixture clock.
- `crates/arb-meteora-dlmm/tests/live_slot_vector.rs` — `live_same_slot_bundle_commons_quote_is_recorded_adapter_rejects_clock_behind_pair`. The recorded `commons` numbers stay. The adapter rejects this bundle because fixture `block_time_unix` 1_700_000_000 is behind the pair's `last_update_timestamp`.

### `tests/fixtures.rs` (35 tests) — representative coverage

| Test name | What it proves |
| --- | --- |
| `quote_matches_1_to_1_bin_without_fee` | Parity on trivial bin |
| `adapter_quote_matches_independent_sdk_math_with_fees_across_bins` | Multi-bin fee math vs commons |
| `volatility_accumulator_raises_fee_monotonically_and_matches_sdk_formula` | Dynamic fee formula |
| `dynamic_fees_cover_power_factor_decay_window_and_collect_only_y` | Decay + `OnlyY` |
| `token_2022_transfer_fees_*` | Transfer fee on input/output legs |
| `bitmap_extension_serves_*` | Extended bitmap walk |
| `depth_profile_absorbable_input_matches_quote_consumption` | Depth hint vs quote (no-fee ceiling) |
| `golden_quote_matches_pinned_commons_without_host_or_composition_deduction` | Fee split semantics |
| `instruction_building_rejects_drifted_state` | Provenance digest guard |

Full list: `rg '#\[test\]' crates/arb-meteora-dlmm/tests/fixtures.rs`.

### Fixture directories

| Path | Role |
| --- | --- |
| `crates/arb-meteora-dlmm/tests/fixtures/same_slot_etad/` | Canonical CI bundle (`CANONICAL_VECTOR.txt`) |
| `crates/arb-meteora-dlmm/tests/fixtures/sdk_mainnet/EtAdVRLFH22rjWh3mcUasKFF27WtHhsaCvK27tPFFWig/` | SDK-historical bytes + adjunct `bin_array_3` |
| `crates/arb-meteora-dlmm/tests/fixtures/live_mainnet/` | Archived live pull (drift / liquidity notes in [`VALIDATION_TEST_VECTORS.md`](VALIDATION_TEST_VECTORS.md)) |

---

## Risks and gaps

| ID | Severity | Finding | Mitigation / status |
| --- | --- | --- | --- |
| G1 | High | No `simulateTransaction` / program-binary parity at this pin | [`ON_CHAIN_VALIDATION.md`](ON_CHAIN_VALIDATION.md); artifact **is** available at the pin (`artifacts/lb_clmm.so`, SHA-256 `2BBC929A…`, byte-identical local copy), but the parity run has not been executed |
| G2 | Medium | Depth / `bin_rate_and_input` **excludes** trading and transfer fees | Optimizer must re-quote; see [`IMPLEMENTATION_GAP_ANALYSIS.md`](IMPLEMENTATION_GAP_ANALYSIS.md) §3 |
| G3 | Medium | Historical vectors may mix snapshot times (`bin_array_3` adjunct) | Prefer `same_slot_etad`; refresh via `fetch_live_pool_vector.py` |
| G4 | High (SDK) | Corrupt `collect_fee_mode` → quoted as input fee (`commons/src/extensions/lb_pair.rs::fee_on_input`) | Adapter now fails closed at decode (`validate_collect_fee_mode`), with test `unknown_collect_fee_mode_is_rejected_instead_of_priced_as_input_fee`; deliberate deviation per AGENTS rule 10 |
| G5 | Low | `end_bin` always `None` | Consumers cannot read landing bin from quote |
| G6 | Medium | `lb_pair` drift between subscribe and execute | `provenance.account_digests` + reject on build if drift |
| G7 | Low | Exact-out not exposed on `DexAdapter` | Do not invert exact-in |
| G8 | Low | Host referral fee unmodeled | Consistent with absent host account in ix |

---

## Related KB pages

- [`02-bin-price-and-liquidity.md`](02-bin-price-and-liquidity.md) — price ladder and bin inventory
- [`03-swap-algorithm.md`](03-swap-algorithm.md) — walk and per-bin fills
- [`04-dynamic-fees.md`](04-dynamic-fees.md) — fee units and decay
- [`05-token-2022.md`](05-token-2022.md) — transfer fees
- [`VALIDATION_TEST_VECTORS.md`](VALIDATION_TEST_VECTORS.md) — vectors and golden numbers
- [`IMPLEMENTATION_GAP_ANALYSIS.md`](IMPLEMENTATION_GAP_ANALYSIS.md) — adapter vs SDK gaps
- [`SDK_SOURCE_INDEX.md`](SDK_SOURCE_INDEX.md) — file map for pinned `commons`

---

## Unresolved questions

Tracked in [`OPEN_QUESTIONS.md`](OPEN_QUESTIONS.md): on-chain program source parity, invalid collect-fee mode policy, and whether to add simulateTransaction harness for mainnet pools.

**Audit completion:** Documentation-only pass; adapter logic unchanged. Re-run `cargo test -p arb-meteora-dlmm` after any change to pin, adapter, or fixtures.
### Exact-in full-consumption invariant (verified against pinned commons)

`commons::quote_exact_in` can return `Ok(QuoteExactInResult)` when the supplied bin-array
prefix is exhausted before the requested input is consumed. The result exposes
`amount_left`; the pinned SDK documentation/source states that this value is
the input the pool could not consume, and the on-chain swap rejects a non-zero
value with `NotConsumingFullAmountIn`. Therefore `Ok` is not sufficient evidence
of an executable exact-in quote.

The adapter now:
- accepts a quote only when `amount_left == 0`;
- expands the loaded bin-array budget when the current bounded set is exhausted;
- rejects when the budget is exhausted and input remains; and
- selects the shortest remaining-account prefix only when that prefix also
  produces `amount_left == 0`.

Evidence: pinned `commons` revision `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1`,
`QuoteExactInResult.amount_left` and `quote_exact_in` in
`Solana-DeFi-Knowledge/04-REFERENCES/MeteoraAg-dlmm-pro-sdk-commons-src-quote.rs`
(commit mirror `3e3347185b73db158a9994c1aa9a09f7719e22fe`). The test
`quote_rejects_partial_input_consumption_when_bin_arrays_run_out` proves the
adapter does not turn a partial fill into a route quote.
