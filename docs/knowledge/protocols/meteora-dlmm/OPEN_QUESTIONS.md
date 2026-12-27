# Open questions

Unresolved after the 2026-12-08 pass. None of these were guessed into the
formula pages.

1. **Deployed bytecode versus `commons` `1532e54`.** BPF artifacts ship in the
   pinned SDK checkout (`artifacts/lb_clmm.so`). Run
   `tests/fixtures/scripts/run_commons_swap_integration.ps1` locally for program-test
   evidence. No `solana program dump` of live mainnet bytecode and no in-repo RPC
   `simulateTransaction` harness yet. Default CI remains quote-level only.

2. **Live pool vector.** Addressed for quotes (not simulation):
   `VALIDATION_TEST_VECTORS.md`, `tests/fixtures/sdk_mainnet/…`, and
   `tests/sdk_historical_vector.rs`. Live pull at slot `479042184` under
   `tests/fixtures/live_mainnet/`. Residual: same-slot bundle, operator RPC
   policy, and `simulateTransaction` vs `quote_exact_in`.

3. **Composition fee implementation site.** The formulas page describes it.
   `commons/src` has no `composition_fee` symbol. It may live only in the
   closed program or in the TypeScript client. Irrelevant to swap quotes
   until a deposit path is built.

4. **Reward update during swap.** The formulas page says v2 swaps can split
   rewards across crossed bins. The exact-in quote return struct has no
   reward fields. Whether a swap changes bin reward checkpoints in a way
   that affects output was not confirmed. Output math read here does not
   subtract rewards from `amount_out`.

5. **`fee_on_input` on an invalid mode byte.** The SDK treats unknown modes
   as input-fee. On-chain behavior for the same byte is unknown without the
   program.

6. **GitHub `MeteoraAg/docs` MDX versus Mintlify.** `docs/meteora/00-index.md`
   still points at the GitHub tree. Those URLs were not re-fetched. Prefer
   `https://docs.meteora.ag/` until someone checks the GitHub tree.

7. **DLMM Pro program id and whether any "DLMM" pool in the bot universe is
   actually Pro.** This KB does not list a Pro program id because the Pro
   pages were not fully read. A pool owned by a different program must not
   enter `arb-meteora-dlmm`.

8. **Current paid RPC plan for the VPS.** Vendor list prices were collected.
   The host, plan, and WebSocket connection count actually configured in
   `/etc/solana-hft` were not read. Do not put that host's secrets into this
   file.

9. **Multi-bin variable-fee `cargo test` (workspace).** Addressed in
   `crates/arb-meteora-dlmm/tests/fixtures.rs`:
   `volatility_accumulator_raises_fee_monotonically_and_matches_sdk_formula`
   (accumulator math) and
   `adapter_quote_matches_independent_sdk_math_with_fees_across_bins`
   (two-bin exact-in quote with rising variable fee vs an independent
   formula mirror). No live RPC or `lb_clmm.so`. Residual: only
   `golden_quote_matches_pinned_commons_without_host_or_composition_deduction`
   calls `commons::quote_exact_in` directly (single bin). A second direct
   SDK call on the two-bin ladder would be optional redundancy, not required
   for adapter parity. `06-numerical-validation.md` defers multi-bin variable
   fee to those Rust tests (not the Python script).

10. **Host fee if `hostFeeIn` is ever a real token account.** Current build
    uses the program-id placeholder. The on-chain host transfer was not
    executed.

11. **`end_bin` on `ProtocolQuote`.** Pinned `commons::quote_exact_in`
    mutates a copied `LbPair` and returns only `amount_out`, `fee`, and
    `protocol_fee`. The adapter leaves `end_bin` as `None` rather than
    copying the depth-walk landing bin. Filling it would require a commons
    API change or a second walk that is not the quote.

12. **Remaining bin-array accounts versus the commons quote walk.**
    Quote remaining accounts are now the minimal prefix of
    `commons::get_bin_array_pubkeys_for_swap` that still lets
    `commons::quote_exact_in` succeed. Fixture tests cover single-array,
    two-array, and limit-order crossings. This is quote/SDK account parity,
    not on-chain `simulateTransaction` evidence.

13. **DLMM Pro tick-array PDA seed endianness — UNVERIFIED (2026-12-27).**
    Code uses `i32` little-endian at
    `crates/arb-meteora-dlmm-pro/src/lib.rs:1750-1755`
    (`derive_tick_array`: `&tick_array_index.to_le_bytes()`). No upstream
    `dlmm-pro-commons` source is in this repo to cross-check the byte order
    (BE vs LE) or sign handling. Needs differential vectors / upstream
    cross-check for negative indexes (e.g. `-1`, `-300`) before tick-array
    PDA derivation for negative ranges can be called verified. This KB
    covers classic `lb_clmm` only; DLMM Pro endianness is recorded here at
    the evidence pass's direction and does not change any `lb_clmm` claim.
    **Resolution 2026-12-27 — VERIFIED_IN_OFFICIAL_SDK (closed).** Upstream
    `MeteoraAg/dlmm-pro-sdk@908b1d8c46c26b86b0b42ad3ce2a6db787a238a8`
    `commons/src/pda.rs::derive_tick_array` is
    `[TICK_ARRAY_PREFIX, pool, tick_array_index.to_le_bytes()]` under
    `dlmm_pro::ID` (LE), with
    `TICK_ARRAY_PREFIX = b"tick_array"` in `commons/src/constants.rs`;
    TS mirror `src/helpers/pda.ts::deriveTickArray` uses
    `writeInt32LE`. Local LE code was correct; no seed change. Pinned by
    `derive_tick_array_uses_upstream_i32_le_seed` in
    `crates/arb-meteora-dlmm-pro/src/lib.rs` (indexes -300, -1, 0, 1,
    expected PDAs rebuilt from literal seeds). Sources:
    https://github.com/MeteoraAg/dlmm-pro-sdk/blob/908b1d8c46c26b86b0b42ad3ce2a6db787a238a8/commons/src/pda.rs
    and
    https://github.com/MeteoraAg/dlmm-pro-sdk/blob/908b1d8c46c26b86b0b42ad3ce2a6db787a238a8/commons/src/constants.rs
    Tick-index math also checked same pin: upstream
    `commons/src/extensions.rs::TickArray::get_tick_index_from_tick_id`
    (`div_euclid(spacing).div_rem(128)`, truncated remainder, -1 when
    negative with non-zero remainder) and TS `tickIndexFromId` in
    `src/helpers/tick_array.ts` match local `get_tick_index_from_tick_id`;
    no change.
