# Implementation gap analysis

Compared the pinned `commons` revision `1532e54` and the docs fetched
2026-12-08 with `crates/arb-meteora-dlmm/src/lib.rs` (dirty worktree) and
the DLMM study docs. No production rewrite was applied. One documentation
correction is recorded in the completion report (`docs/DYNAMIC_FEES.md`).

Severity: **critical** (wrong quote or unsafe live path), **high** (silent
wrong fee or missed reject), **medium** (missing field or stale doc),
**low** (reporting only).

## Aligned

| Behavior | Evidence |
| --- | --- |
| Quotes call `commons::quote_exact_in` rather than a local AMM | `lib.rs` lines 1006-1016 |
| Adapter does not open RPC or WebSocket | Crate design comment and imports |
| Owner checks on pair, bin array, bitmap, oracle | `decode_*` early in `lib.rs` |
| `lb_pair.oracle` / `reserve_x` / `reserve_y` equal the derived PDAs | `validate_pair_pdas` in `decode_lb_pair` |
| Reserve token accounts have the pool as authority and the pair mint | `validate_reserve_account` |
| Unknown `collect_fee_mode` rejects instead of pricing as `InputOnly` | `validate_collect_fee_mode` in `decode_lb_pair` |
| `protocol_fee > total_fee` rejects | `non_protocol_fee` lines 838-844 |
| Transfer hooks and unknown mint extensions reject | lines 392-401 |
| `Swap` vs `Swap2` follows token-program flags | lines 1186-1240 |
| `hostFeeIn` is the program id (Anchor optional absent) | lines 1197 and 1217. Matches "no host" in the quote |
| WebSocket account feed requests `confirmed` | `data_feed.rs` lines 586 and 643 |
| Disabled pair, unreached activation, and a clock behind `last_update_timestamp` reject before the bin walk | `validate_quote_preconditions`. Pinned `commons` still quotes a negative elapsed (it skips `update_references`); the adapter does not. The same-slot fixture clock 1_700_000_000 is behind that pair |
| Live submit default | `Config::default` is `AppMode::Shadow` with `enable_live_submit=false` and signer `Disabled`. Live submit needs explicit env flags plus `I_UNDERSTAND_LIVE_TRADING=1`. |

## Gaps

### 1. Exact-out is not on the adapter — medium

`commons::quote_exact_out` exists. `DexAdapter` for DLMM only implements
exact-in. Sizing must stay on exact-in candidates. Inverting exact-in is
unsafe because of ceil/floor and the exact-out protocol delta
(`quote.rs` lines 366-380). No code change: the trait path used by the
strategy is exact-in.

### 2. `end_bin` is always `None` — low

Pinned `commons::quote_exact_in` copies `LbPair` and `SwapExactInQuote` has
`amount_out`, `fee`, and `protocol_fee` only. There is no ending bin to
copy onto `ProtocolQuote`. The depth walk's local end id is not a quote, so
it is not written here. Not a quote-amount bug. See `OPEN_QUESTIONS.md` #11.

### 3. Depth hints shrink by the current trading fee; transfer fees stay out — low

`bin_rate_and_input` shrinks the absorbable-input ceiling by
`LbPair::get_total_fee` after `update_references` and
`update_volatility_accumulator`. A zero rate leaves the price ratio
unchanged. Token-2022 transfer fees are still not in the hint. The
admission number remains `quote_exact_in`.

### 4. Corrupt `collect_fee_mode` becomes input-fee — fixed in adapter

`commons::fee_on_input` returns `true` when the `u8` is not 0 or 1
(`lb_pair.rs` lines 279-282) instead of returning an error, so a corrupted
parameter would be quoted as `InputOnly`. The adapter now calls
`validate_collect_fee_mode` in `decode_lb_pair` and rejects an unknown mode
with `RiskRejection::PoolState` (AGENTS rule 10). This is a deliberate,
fail-closed divergence from `commons`; the test
`unknown_collect_fee_mode_is_rejected_instead_of_priced_as_input_fee` covers it.

### 5. `BothToken` in older project notes — medium documentation

`docs/DYNAMIC_FEES.md` named `CollectFeeMode::BothToken`. The pinned SDK
enum is only `InputOnly` and `OnlyY`. The line was corrected so later edits
do not implement a third mode. Fixture tests were not claiming `BothToken`
in Rust.

### 6. No on-chain parity proof at this pin — high residual risk

The SDK test module loads `artifacts/lb_clmm.so` and also has mainnet RPC
tests that were not run. This pass did not simulate a swap. Quote parity
with the deployed program is `UNVERIFIED`. The adapter's claim of inherited
parity is only as strong as the unpublished match between this `commons`
revision and program `LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo`.

### 7. Referral host fee unmodeled — low for the current instruction

The built instruction passes no host account. `split_fee` does not subtract
`HOST_FEE_BPS`. If a future change passes a real host token account, both
the quote and the profit ledger must be updated together. Leaving the
sentinel as the program id is consistent.

### 8. Interest-bearing mints are allowed — low

The adapter allows `InterestBearingConfig` and quotes raw units. That is
correct for raw-amount routes of the same mint. It is wrong if any caller
converts UI amounts before quoting. No such conversion was found in the
adapter.

### 9. Empty `swap2` remaining-account slices — low, intentional

Hooks are rejected, so empty slices match the supported set. A mint that
gains a hook after subscribe time must fail the next quote via the
extension check. That depends on mint account updates being in the
subscription set. Discovery includes both mints (`discover_account_keys`).

### 10. Yellowstone is present and off the production quote path

`apps/bot/src/yellowstone_grpc.rs` is in the tree. The worker starts only
when `GRPC_ENDPOINT` is set, and the default bot build does not enable the
`geyser` feature. The quote hot path reads the confirmed WebSocket store.
gRPC is not the production account feed.

### 11. `last_update_timestamp` is not written by the quote helper — low

`update_references` reads it and does not store the new time. Safe for a
single `quote_exact_in` call. Unsafe if mutated pair state is reused. The
adapter passes `&state.lb_pair` by reference; `quote_exact_in` copies it.
No bug in the current call shape.

## Not changed in code

Critical item 6 cannot be fixed by a local patch without a program binary
or a simulation against a known pool. Item 4 is now patched (fail-closed
reject). The remaining open items (2, 3, 7, 8, 9, 11) are documented and
intentional until a consumer needs them.

### 12. Partial exact-in fills must not become executable quotes — fixed in adapter

The pinned `commons::quote_exact_in` returns a successful result type even when
the supplied bin arrays are insufficient to consume the requested input.
`QuoteExactInResult.amount_left` is the unconsumed raw input; on-chain swap
rejects non-zero remainder with `NotConsumingFullAmountIn`. Treating this
`Ok` as an executable quote while recording `consumed_input = amount_in`
overstates fill completion and can corrupt net-profit sizing.

The adapter now requires `amount_left == 0` for both the full loaded quote and
the shortest remaining-account prefix. If the loaded arrays are exhausted,
the bounded fetch set is expanded; at the configured cap, a non-zero remainder
rejects closed. Regression coverage:
`quote_rejects_partial_input_consumption_when_bin_arrays_run_out` and the
two-array boundary fixture asserting the exact commons-selected prefix.
