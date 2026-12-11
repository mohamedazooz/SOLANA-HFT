# DLMM Pro Accounts, Instructions, IDL and Rust CPI

## Canonical identities

- Program: `dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n` (mainnet and devnet).
- Access registry: `regUFehW9oycnaV2auYyfqyYjKG1W1uLNT7rtUeemQr`.
- Program IDL: `dlmm_pro 0.1.0`; 40 instructions, 9 accounts, 77 types, 51 errors.
- Access registry IDL: 4 instructions, 2 accounts, 2 types, 1 error.
- TypeScript SDK 0.1.4; Rust `dlmm-pro-commons` 0.1.1; these are not the deployed program version.

## Program account inventory

The published IDL names nine program accounts:

1. `DynamicConfig`
2. `LimitOrder`
3. `Operator`
4. `Oracle`
5. `Pool`
6. `PositionArray`
7. `StaticConfig`
8. `TickArray`
9. `TickArrayBitmapExtension`

Token badges and access permissions belong to the separate access-registry program, not the DLMM Pro program account namespace.

## Variable-length account parsing is mandatory

The fixed Anchor IDL describes account headers but does not fully describe variable-length tails such as:
- Pool extensions, including rewards and activation data;
- Tick entries;
- Position entries;
- Limit-order data entries;
- Oracle observations.

The official account reference warns that ordinary generated Anchor `AccountDeserialize` on the whole account can fail/panic for these variable-length accounts. The supported SDK helpers include `fetchPoolWithExtensions`, `decodePositions`, `decodeTicks`, `decodeLimitOrderData` and `decodeObservations`. Rust commons exposes corresponding `DynamicPool`, `DynamicTickArray`, `DynamicPositionArray`, `DynamicLimitOrder` and `DynamicOracle` parsers.

Parse the pool first, then pass the pool state into tick-array and position-array parsing so the correct extension/reward layout is selected. Do not treat the nine IDL account structs as complete byte-layout definitions.

## Instruction surface

The inspected IDL contains 40 instruction entries, including:
- pool creation: `initializePoolWithStaticConfig`, `initializePoolWithDynamicConfig`, `initializeLaunchPool`;
- tick traversal/state: `initializeTickArray`, `initializeTickBitmapExtension`, `increaseOracleLength`;
- swaps: `swap`;
- positions/liquidity: `openPosition`, `addLiquidity`, `addLiquidityByWeight`, `addLiquidityImbalance`, `removeLiquidity`, `removeLiquidityByBps`, `expandPosition`, `removePosition`, `closePosition`;
- fees/rewards: `claimFee`, `claimPartnerFee`, `claimProtocolFee2`, `claimReward`, `refreshFeesAndRewards`, `setRewardEmission`, `withdrawIneligibleRewards`;
- limit orders: `openLimitOrder`, `cancelLimitOrder`, `closeLimitOrder`, `updateLimitOrderDelegatePermission`;
- administration/configuration: config, operator, status, authority and delegate instructions.

The IDL is the authoritative instruction account/argument source for this exact IDL version. Generate clients from the saved IDL; do not hand-maintain discriminators or account order.

## Rust off-chain quote and CPI boundaries

`dlmm-pro-commons` provides off-chain account parsing, PDA helpers, tick-array selection and `quote_exact_in`. It is not an RPC client and does not provide a high-level instruction builder. Use the generated `dlmm_pro::client::{accounts, args}` types for instruction construction or a program-specific CPI builder built against the pinned IDL.

The Rust README explicitly states:
- `quote_exact_in` follows the on-chain swap loop and includes pool fees over selected tick arrays;
- the result is a snapshot calculation; it does not apply oracle, fee-growth, reward-growth, activation or post-swap variable-fee writes;
- reparse account state before quoting another swap;
- pass the swapper to honor pre-activation allowlists; `None` is conservative;
- `tick_arrays_for_swap` selects the traversal accounts;
- Token-2022 transfer-fee helpers and transfer-hook extra-account-meta helpers exist.

For the TypeScript SDK, `quoteExactIn` returns the quote, tick arrays in traversal order and optional bitmap-extension address. A partial fill (`amountLeft > 0)) must not be sent as a swap: the program requires full input consumption and reverts otherwise.

## Critical HFT snapshot issue

The SDK's convenience `quoteExactIn` path fetches the pool, optional bitmap extension, tick arrays, input/output mint data and Clock through separate RPC operations. The returned quote object does not establish one shared RPC context slot across all those reads.

For SOLANA-HFT:
1. fetch the entire account bundle with one context-bearing RPC response where possible;
2. retain `context.slot` and account write versions;
3. decode all accounts from that immutable snapshot;
4. reject missing, mixed-slot or stale tick arrays;
5. run the same quote math over the snapshot;
6. only then construct the instruction using the returned ordered tick-array list and optional bitmap extension.

This prevents an apparently valid quote from combining a pool state and tick arrays from different slots.

## Fee and output ledger

Preserve separate fields for:
- input Token-2022 transfer fee;
- pool base fee;
- dynamic/variable fee;
- limit-order fee treatment;
- protocol/partner fee allocation;
- output Token-2022 transfer fee;
- gross output, net output and amount left;
- minimum output passed to the swap.

Do not subtract fee allocations twice if the quote already returns net output. Record the exact SDK/program release and the raw fee fields used.

## CPI checklist

- Pin program IDL and generated account/args code.
- Validate pool, reserves, mints and token-program relations.
- Pass tick arrays in the program traversal order from the quote.
- Include the bitmap extension exactly when required by the pool and selected arrays.
- Include Token-2022 transfer-hook remaining accounts when mint extensions require them.
- Include Event CPI accounts when required by the generated instruction context.
- Validate signer seeds and writable/signer flags against the exact IDL.
- Simulate with the complete account set and inspect logs/compute usage.
- Compare execution state deltas with the quote before enabling the adapter.

## Evidence

- Official account page: https://docs.meteora.ag/developer-guides/dlmm-pro/program/accounts
- Official instructions: https://docs.meteora.ag/developer-guides/dlmm-pro/program/instructions
- Official Rust CPI: https://docs.meteora.ag/developer-guides/dlmm-pro/rust-integration/cpi
- Official Rust library: https://docs.meteora.ag/developer-guides/dlmm-pro/rust-integration/library
- Official source: https://github.com/MeteoraAg/dlmm-pro-sdk/tree/908b1d8c46c26b86b0b42ad3ce2a6db787a238a8


## IDL naming and exact swap ABI correction
The IDL JSON stores instruction names in snake_case (for example `initialize_pool_with_static_config`, `initialize_tick_array`, `initialize_tick_bitmap_extension`); generated TypeScript method names are camelCase. The earlier camelCase list in this synthesis describes the TypeScript surface, not literal IDL instruction identifiers.

The exact `swap` ABI is documented in [DLMM Pro Swap Instruction Contract](DLMM-PRO-SWAP-INSTRUCTION-CONTRACT.md): `SwapParameters` has only `input_amount: u64` and `minimum_output_amount: u64`; direction is inferred from user input/output token accounts, not an on-chain `swap_for_y` argument. `RemainingAccountsInfo` encodes typed transfer-hook slices, followed by tick arrays in traversal order. Treat the separate contract document and raw pinned IDL as authoritative for instruction/account names and order.
