# Accounts, PDAs, and bin arrays

Evidence: `VERIFIED_IN_OFFICIAL_SDK` unless noted. Program id from the IDL
and TypeScript constants at the pinned revision:

`LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo`

(`ts-client/src/dlmm/constants/index.ts` lines 6-9, `idl.ts` address field).

Localhost tests use a different id, `LbVRzDTvBDEcrthxfZ4RL6yiq3uZw8bS6MwtdY6UhFQ`.
Do not use that id on devnet or mainnet.

## Seeds

From `commons/src/seeds.rs` and `commons/src/pda.rs`. All PDAs use `dlmm::ID`.

| Account | Seeds |
| --- | --- |
| Bin array | `b"bin_array"`, lb_pair, `i64` bin-array index little-endian |
| Oracle | `b"oracle"`, lb_pair |
| Bitmap extension | `b"bitmap"`, lb_pair |
| Reserve | lb_pair, token mint |
| Position | `b"position"`, lb_pair, base, lower bin id `i32` LE, width `i32` LE |
| Permissionless pair v2 | `min(mint)`, `max(mint)`, bin step `u16` LE, base factor `u16` LE |
| Deprecated pair | `min(mint)`, `max(mint)`, bin step `u16` LE |

Token order in pair PDAs is raw pubkey byte order (`min` / `max`), not symbol
order and not "SOL is always X". Pool field `token_x_mint` / `token_y_mint`
is the on-chain order. Price is Y raw per X raw.

`MeteoraDlmmAdapter::decode_lb_pair` rejects a pair when `oracle`,
`reserve_x`, or `reserve_y` is not the PDA these seeds derive from the pair
and the adapter's program id (`validate_pair_pdas`). The reserve token
accounts themselves must be owned by the pool (`authority == lb_pair`) and
hold the pair mint (`validate_reserve_account`), matching mainnet snapshots.

## PDA derivation cache

`crates/arb-meteora-dlmm/src/pda.rs` centralizes adapter-side derivation in
`PdaDeriver`. Its cache is bounded (default 16,384 entries), shared by cloned
derivers, and keyed by the complete seed identity (including signed bin-array
index and pair-v2 parameters). Cache entries contain only deterministic
addresses and bumps: they do not cache account bytes, ownership, slot, or
quote state. Every snapshot still passes the adapter's owner, discriminator,
pair/index, and provenance checks.

The hot path uses a read/write lock for concurrent cache hits and derives
outside the write lock. FIFO eviction bounds memory. `pda_cache_stats()`
exposes entries, capacity, hits, misses, and evictions for diagnostics only;
these counters must never be used as a quote-validity or execution signal.

## LbPair fields the quote path uses

| Field | Role |
| --- | --- |
| `status` | Must be `PairStatus::Enabled` or the quote errors `Pair is disabled` |
| `pair_type` | `Permission` and `CustomizablePermissionless` also require `current_point >= activation_point` |
| `activation_type` | Slot uses `clock.slot`. Timestamp uses `clock.unix_timestamp` |
| `active_id` | `i32` bin currently trading |
| `bin_step` | `u16` basis points between neighboring bins |
| `parameters` | Static fee, protocol share, function type, collect-fee mode |
| `v_parameters` | Volatility accumulator, volatility reference, index reference, last update timestamp |
| `token_mint_*_program_flag` | `TokenProgram` or `TokenProgram2022` |
| `bin_array_bitmap` | Internal liquidity bitmap, `U1024` |
| `reserve_x`, `reserve_y`, `oracle` | Required swap accounts |
| `reward_infos` | Used only to decide limit-order support when function type is undetermined |

`VariableParameters` names match the docs page
(`VERIFIED_IN_DOCUMENTATION`, accounts guide snippet): volatility accumulator,
volatility reference, index reference, last update timestamp.

## Bin array geometry

Constants (`commons/src/constants.rs`):

| Constant | Value |
| --- | --- |
| `MAX_BIN_PER_ARRAY` | 70 |
| `BIN_ARRAY_BITMAP_SIZE` | 512 |
| Internal bitmap index range | `-512..=511` (`bitmap_range`) |
| `MIN_BIN_ID` / `MAX_BIN_ID` | `-443636..=443636` (comment: 1 bps price fits in Q64.64) |
| `EXTENSION_BINARRAY_BITMAP_SIZE` | 12 |

Index (`BinArray::bin_id_to_bin_array_index`, `bin_array.rs` lines 62-70):

- Rust truncating division of `bin_id` by 70.
- If `bin_id < 0` and the remainder is not 0, subtract 1.

Worked examples (`INDEPENDENTLY_REPRODUCED`, same rule):

| bin id | array index |
| --- | --- |
| 0 | 0 |
| 69 | 0 |
| 70 | 1 |
| -1 | -1 |
| -70 | -1 |
| -71 | -2 |

Lower bin id of array `index` is `index * 70`. Upper is `lower + 69`.
Swap direction X to Y (`swap_for_y = true`) walks toward lower bin ids.
Y to X walks toward higher bin ids.

`get_bin_array_pubkeys_for_swap` walks the internal bitmap, then the
extension when the index is outside `-512..=511`. A missing extension when
the next array is outside that range stops the search. The adapter maps
that failure to a missing-account rejection when the error text contains
`BitmapExtensionAccountIsNotProvided`.

## Quote account set

`quote_exact_in` needs the pair, the bin arrays that contain liquidity in
the swap direction, both mint accounts (for transfer-fee epoch math), an
optional bitmap extension, and a `Clock` (`slot`, `unix_timestamp`, `epoch`).

Swap instruction accounts from the IDL include reserves, mints, oracle,
user token accounts, token programs, event authority PDA, optional
`hostFeeIn`, and bin arrays as remaining accounts. `swap2` also names the
SPL memo program and a `remaining_accounts_info` slice list for hooks.

Anchor optional `hostFeeIn` is omitted by the TypeScript SDK (`hostFeeIn: null`).
The Rust adapter passes the program id, which is the usual Anchor "absent
optional account" placeholder. The quote helper does not apply `HOST_FEE_BPS`
unless a host bps value is passed into `Bin::swap`. `quote_exact_in` uses
`split_fee` and does not subtract a host fee. Treat a real referral host as
unmodeled: do not assume the quoted protocol fee already paid a host.
