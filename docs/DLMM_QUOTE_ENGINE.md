# Meteora DLMM Quote Engine

## 1. Architecture & Protocol Purity
`crates/arb-meteora-dlmm` implements `DexAdapter` (`MeteoraDlmmAdapter`) over immutable `SnapshotView` snapshots (`AGENTS.md #4, #5, #9, #10`).
- **No Network Ownership:** `MeteoraDlmmAdapter` never opens HTTP RPC or WebSocket connections.
- **Zero-Float Math:** All price, fee, transfer-fee, execution price, and price impact calculations execute strictly in integer / Q64.64 fixed-point arithmetic.
- **Official Quote Parity:** Exact-in swap evaluation delegates directly to the pinned `commons::quote_exact_in` implementation (`github.com/MeteoraAg/dlmm-sdk`, rev `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1`), avoiding custom DEX math drift (`AGENTS.md #7`).

## 2. State Decoding & Account Validation
Before quoting or building swap instructions, `MeteoraDlmmAdapter::load_quote_state_with_take` validates every account in `SnapshotView`:
1. **`LbPair` (`decode_lb_pair`)**: Checks `snap.owner == self.program_id`, 8-byte Anchor discriminator (`LbPair::DISCRIMINATOR`), and `pod_read_unaligned_skip_disc::<LbPair>`.
2. **`BinArray` (`decode_bin_array`)**: Checks `snap.owner == self.program_id`, 8-byte Anchor discriminator (`BinArray::DISCRIMINATOR`), `decoded.lb_pair == *pool`, PDA equality `derive_bin_array_pda(*pool, decoded.index).0 == key`, and uniqueness of `decoded.index`.
3. **`BinArrayBitmapExtension` (`decode_bitmap_extension`)**: Checks `snap.owner == self.program_id`, 8-byte `BinArrayBitmapExtension::DISCRIMINATOR`, `snapshot.pubkey == bitmap_ext_key`, and `decoded.lb_pair == *pool`.
4. **Reserves (`validate_reserve_account`)**: Verifies `reserve_x` / `reserve_y` are owned by `lb_pair.get_token_programs()`, at least `165` bytes long, match `token_x_mint` / `token_y_mint` at byte offset `0..32`, and are not `AccountState::Frozen` at offset `108`.
5. **Oracle (`validate_oracle_account`)**: Verifies `self.program_id` ownership and 8-byte `ORACLE_DISCRIMINATOR` (`[139, 194, 131, 179, 140, 179, 229, 244]`).
6. **Token Mints (`mint_account_from_snapshot`)**: Verifies SPL Token or Token-2022 ownership, unpacks `StateWithExtensions::<Mint>`, propagates TLV errors explicitly, allows known metadata/fee/interest extensions (`TransferFeeConfig`, `MintCloseAuthority`, `MetadataPointer`, `TokenMetadata`, `GroupPointer`, `TokenGroup`, `GroupMemberPointer`, `TokenGroupMember`, `InterestBearingConfig`), rejects frozen `DefaultAccountState`, and explicitly rejects `TransferHook` and any unsupported Token-2022 extension (`NonTransferable`, `Pausable`, `PermanentDelegate`, `ConfidentialTransferMint`, etc.).

## 3. Bin Price, Execution Price & Price Impact
- **Q64.64 Price Basis:** `bin.price` stores `X`-raw per `Y`-raw in `Q64.64` (`1 << 64`), matching `P(i) = (1 + bin_step / 10_000)^i` computed via `commons::get_price_from_id(bin_id, bin_step)`.
- **Spot Price:** Determined from the active bin's `price` (falling back to `get_price_from_id(lb_pair.active_id, lb_pair.bin_step)` when `bin.price == 0`); inverted as `mul_div_floor(2^64, 2^64, p)` for `Y -> X`.
- **Execution Price (`execution_price_x64`):** `mul_div_floor(amount_out, 2^64, amount_in)`.
- **Price Impact (`price_impact_bps`):** Integer basis-point deviation between `execution_price_x64` and `spot_price_x64` (`abs_diff * 10_000 / spot`, rounded to nearest bps via `spot / 2`).
- **Token-2022 Transfer Fees:** `calculate_transfer_fee_excluded_amount` / `calculate_transfer_fee_included_amount` run against `clock.epoch` from `SnapshotView.clock`. If input and output Token-2022 transfer fees are non-zero, they are reported in `ProtocolQuote::{input_transfer_fee, output_transfer_fee}` without double-counting them on top of `commons::quote_exact_in`.

## 4. Bin Traversal, Depth & Swap Instruction Integrity
- **Adaptive Array Expansion:** `quote_exact_in` starts at `self.bin_array_take_count` and doubles up to `self.max_bin_arrays` when `commons::quote_exact_in` runs out of loaded arrays and more arrays could exist.
- **Depth Boundaries (`bin_ladder_boundaries_from_state`):** Walks hydrated `BinArray`s in swap order (`descending index` for `X -> Y`, `ascending index` for `Y -> X`), skipping empty array gaps consistently with `commons::quote_exact_in`.
- **Multi-DEX Routing (`MultiDexRouter`):** `crates/arb-protocol-interface/src/router.rs` forwards `depth_profile` and `depth_boundaries` cleanly to the selected venue adapter.
- **Digest-Locked Instruction Building (`build_swap_instruction`):** Re-verifies snapshot digests match `ProtocolQuote.provenance.account_digests`, rejects slot/state drift, and builds `Swap` (SPL Token) or `Swap2` (Token-2022 / `MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr`) using `self.program_id`.
