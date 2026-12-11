# DLMM Pro Swap Instruction — Exact IDL Contract

**Pinned IDL:** `dlmm_pro 0.1.0` at `MeteoraAg/dlmm-pro-sdk@908b1d8c46c26b86b0b42ad3ce2a6db787a238a8`.

## Exact IDL instruction name and arguments

IDL instruction name: `swap`.

Arguments:
- `parameters.input_amount: u64`
- `parameters.minimum_output_amount: u64`
- `remaining_accounts_info.slices: Vec<RemainingAccountsSlice>`

`SwapParameters` contains only input amount and minimum output amount. There is **no on-chain `swap_for_y` boolean argument**. Direction is implied by the user's input/output token accounts relative to the pool's X/Y mints. `swapForY` is an off-chain quote/traversal parameter.

## Fixed account metas in IDL order

| # | Account | Writable | Signer | Optional / note |
|---:|---|---:|---:|---|
| 1 | `pool` | Yes | No | Relations to bitmap extension and oracle |
| 2 | `pool_authority` | No | No | Fixed address `FSUXyUKbTJ4A5Ccz5M6Uo4J2myc3RsDKTPU9vZwyeXru` |
| 3 | `tick_array_bitmap_extension` | Yes | No | Optional |
| 4 | `reserve_x` | Yes | No | Related to pool |
| 5 | `reserve_y` | Yes | No | Related to pool |
| 6 | `user_token_in` | Yes | No | Input account |
| 7 | `user_token_out` | Yes | No | Output account |
| 8 | `referral` | Yes | No | Optional |
| 9 | `token_x_mint` | No | No | Related to pool |
| 10 | `token_y_mint` | No | No | Related to pool |
| 11 | `oracle` | Yes | No | Pool oracle |
| 12 | `user` | No | Yes | Transaction signer |
| 13 | `token_x_program` | No | No | X mint token program |
| 14 | `token_y_program` | No | No | Y mint token program |
| 15 | `memo_program` | No | No | Fixed Memo program |
| 16 | `event_authority` | No | No | Event CPI authority |
| 17 | `program` | No | No | DLMM Pro program |

## Remaining-account encoding

IDL types:
- `RemainingAccountsInfo { slices: Vec<RemainingAccountsSlice> }`
- `RemainingAccountsSlice { accounts_type: AccountsType, length: u8 }`
- `AccountsType`: `TransferHookX`, `TransferHookY`, `TransferHookReferral`, `TransferHookReward`.

The official Rust helper states the order is **transfer-hook slices first, then tick arrays**. The tick arrays are not a named fixed account in the swap IDL; they are passed as remaining accounts in the exact traversal order.

The TypeScript SDK resolves:
- the transfer-hook extra-account metas;
- the optional bitmap extension;
- the ordered tick arrays;
- `remainingAccountsInfo` plus the concatenated `remainingAccounts`.

The transfer-hook helper resolves metas for a zero transfer amount. If a Token-2022 hook derives extra accounts based on the actual amount, those amount-dependent metas must be supplied explicitly.

## Required builder behavior

1. Quote exact-in from a complete snapshot and derive direction from the selected input/output mints.
2. Reject a quote with `amountLeft > 0`; the on-chain swap requires full input consumption.
3. Pass the bitmap extension as fixed account #3 only when required.
4. Pass X/Y reserve, mint and token-program accounts in the IDL order.
5. Build `RemainingAccountsInfo` slices matching the exact remaining-account array lengths and categories.
6. Put transfer-hook accounts first, then tick arrays in the quote's traversal order.
7. For `swapForY`, tick-array traversal is descending; for the reverse direction it is ascending.
8. Include referral slice/accounts only when referral behavior is active.
9. Keep oracle writable and include Memo, event authority and program accounts.
10. Simulate the final instruction with the exact metas and remaining accounts; do not simulate a reduced account list.

## Integration implication

The IDL's fixed account list alone is not a complete swap account set. The variable remaining-account contract is part of the instruction ABI. A scanner may quote correctly and still fail execution if it omits the bitmap extension, misorders tick arrays, mis-encodes hook slices or selects the wrong token program.

## Source files

- `04-REFERENCES/MeteoraAg-dlmm-pro-sdk-commons-idls-dlmm_pro.json`
- `04-REFERENCES/MeteoraAg-dlmm-pro-sdk-commons-src-remaining_accounts.rs`
- `04-REFERENCES/MeteoraAg-dlmm-pro-sdk-src-helpers-remaining_accounts.ts`
- `04-REFERENCES/MeteoraAg-dlmm-pro-sdk-src-helpers-transfer_hook.ts`
- `04-REFERENCES/MeteoraAg-dlmm-pro-sdk-src-types.ts`
