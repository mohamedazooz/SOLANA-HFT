# BinArray Layout, Negative Indices & Bitmap Extension

## 1. Constants & PDA Derivation
Each Meteora DLMM `BinArray` stores **70 bins** (`commons::MAX_BIN_PER_ARRAY == 70`).

- **Array Index Mapping (`BinArray::bin_id_to_bin_array_index`):**
  Uses Euclidean division `bin_id.div_euclid(70)`:
  - `bin_id = 0..=69` -> `array_index = 0`
  - `bin_id = 70..=139` -> `array_index = 1`
  - `bin_id = -1..-70` -> `array_index = -1` (bin range `-70..=-1`)
  - `bin_id = -71..-140` -> `array_index = -2` (bin range `-140..=-71`)
- **BinArray PDA:** Derived via `commons::derive_bin_array_pda(pool, index)` with seeds `["bin_array", lb_pair, index.to_le_bytes()]` under the DLMM program ID.
- **Bitmap Extension PDA:** Derived via `commons::derive_bin_array_bitmap_extension(pool)` with seeds `["bitmap", lb_pair]`.

## 2. Internal Bitmap vs `BinArrayBitmapExtension`
`LbPair::bin_array_bitmap` (`[u64; 16]`, 1,024 bits) covers array indices **`-512..=511`** (bins `-35,840..=35,839`):
- Array indices inside `-512..=511` map directly to the internal 1024-bit bitmap in `LbPair`.
- Array indices outside `-512..=511` (`< -512` or `>= 512`) live in the optional on-chain `BinArrayBitmapExtension` account (`positive_bin_array_bitmap` and `negative_bin_array_bitmap`).

## 3. Fail-Closed Extension & Missing-Account Policy
False quotes must never be emitted when required bitmap metadata is absent (`BitmapExtensionAccountIsNotProvided`):
1. **Discovery (`discover_account_keys`):**
   - Inspects `LbPair` and calculates `active_array_idx = BinArray::bin_id_to_bin_array_index(lb_pair.active_id)`.
   - If `active_array_idx` is outside `-512..=511` or `get_bin_array_pubkeys_for_swap` reports `BitmapExtensionAccountIsNotProvided` when `bitmap_ext` is missing from `bootstrap`, `discover_account_keys` promotes `bitmap_ext_key` into **`DiscoveredKeys.required`** instead of `optional`.
   - When `bitmap_ext` is already present in `bootstrap` and valid (`lb_pair == *pool`), it is also placed in `required` alongside the discovered `BinArray` keys.
2. **Quoting (`load_quote_state_with_take` & `quote_exact_in`):**
   - If `required_bin_array_keys_with_take` sees `!(-512..=511).contains(&active_array_idx)` or `BitmapExtensionAccountIsNotProvided` without `bitmap_ext`, it returns `ArbError::Risk(RiskRejection::MissingAccount(bitmap_ext_key))`.
   - During the adaptive `quote_exact_in` loop, if swapping traverses past the `-512..=511` boundary and `commons::quote_exact_in` returns `BitmapExtensionAccountIsNotProvided`, `MeteoraDlmmAdapter` explicitly converts that into `MissingAccount(bitmap_ext_key)`.
3. **Direction Ordering & Gap Traversal (`bin_ladder_boundaries_from_state`):**
   - `X -> Y` walks `arr.index <= active_array_idx` in descending order, starting each bin array at `active_id.min(upper_bin)` down to `lower_bin`.
   - `Y -> X` walks `arr.index >= active_array_idx` in ascending order, starting at `active_id.max(lower_bin)` up to `upper_bin`.
   - Uninitialized bin arrays between active initialized segments are skipped seamlessly across gaps rather than halting prematurely.
