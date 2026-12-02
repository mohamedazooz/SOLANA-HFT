# Meteora DLMM BinArray Engineering — Phase F

## Executive decision

The adapter continues to use Meteora's official Rust `commons` quote and PDA helpers, pinned in `crates/arb-meteora-dlmm/Cargo.toml`. We do **not** replace protocol quote math with a local approximation. Phase F hardens account identity and removes repeated per-quote indexing work.

## 1. Bin / BinArray geometry

- `MAX_BIN_PER_ARRAY = 70`: each `BinArray` contains 70 consecutive bins.
- `BinArray.index` is the signed array index. Its covered bin IDs are `index * 70 .. index * 70 + 69`.
- The official `BinArray::bin_id_to_bin_array_index` conversion must be used. In particular, negative bin IDs require mathematical floor semantics; Rust integer division truncates toward zero and is not a safe substitute.
- The account PDA is derived from `bin_array`, `lb_pair`, and the signed array index. The adapter now verifies the decoded index reproduces the exact requested PDA and that the decoded `lb_pair` equals the pool.

## 2. Active bin, direction and price

The authoritative active bin is `LbPair.active_id`; the authoritative step is `LbPair.bin_step`. Do not infer either from a UI price or from the first non-empty bin.

| Swap direction | Meaning | Bin walk |
|---|---|---|
| `swap_for_y = true` | X -> Y | descending bin IDs (`active_id`, `active_id - 1`, ...) |
| `swap_for_y = false` | Y -> X | ascending bin IDs (`active_id`, `active_id + 1`, ...) |

The price curve is conceptually `P(i) = (1 + bin_step / 10_000)^i`, represented by the protocol's Q64.64 arithmetic. The adapter uses the decoded bin's stored price when populated and Meteora's official `get_price_from_id` helper only as the zero-price fallback. Never use `f64`, `powf`, or a hand-written floating-point exponent for execution math.

The output side of each bin is direction-dependent:
- X -> Y consumes `amount_y` liquidity and converts it to X input using `ceil(amount_y * 2^64 / price_x64)`.
- Y -> X consumes `amount_x` liquidity and converts it to Y input using `ceil(amount_x * price_x64 / 2^64)`.

These values are conservative **depth hints**, not final quotes. They exclude dynamic swap fees and Token-2022 transfer fees. The official `quote_exact_in` remains authoritative for amount out, fee and protocol fee.

## 3. How many BinArrays should be carried?

There is no globally correct fixed count. The official SDK helper `get_bin_array_pubkeys_for_swap` selects initialized arrays in the requested direction using the pool bitmap and optional bitmap extension. Its `count` is a discovery/fetch budget, not a proof that a swap of any size fits.

Current policy:
- The adapter passes `risk.max_bin_arrays_per_swap` directly to the official directional helper as its BinArray selection count.
- Default hard cap and fetch count: **4 arrays per swap**.
- The config validator allows a larger bounded value (up to 32), but the default remains 4. Raising it requires measured V1 serialized size, loaded account data, compute units, latency and quote parity for the intended pools.
- If the official helper requires more arrays than the configured cap, or a required account is missing, reject the route. Do not synthesize an array or silently shorten the walk.
- This revision uses a fixed configured directional selection count; it does **not** yet perform quote-error-driven adaptive refetch from 1..N. Such retries should be added only after the pinned SDK exposes a typed, unambiguous insufficient-array error and the ingestion layer can hydrate the newly required accounts without quoting a partial snapshot.

Why 4? It is a conservative, bounded initial operating point for the current route shape, not a protocol guarantee. There is no universal count that guarantees capacity: actual requirements depend on active bin, direction, initialized-array bitmap, liquidity distribution, trade size and transaction account budget. The quote must still succeed against the complete loaded arrays using the official SDK.

## 4. Bitmap and bitmap-extension semantics

The pool's inline `bin_array_bitmap` covers the signed array-index range `-512..=511` (1024 bits). Outside this range, the `BinArrayBitmapExtension` is required; it has separate positive and negative bitmap pages. The adapter delegates bit interpretation and directional initialized-array selection to the pinned official SDK helper.

Rules:
1. Never reinterpret the bitmap as a byte array with guessed endianness.
2. Never use the bin ID directly as a bitmap bit index; bitmap bits address **BinArray indexes**, not individual bins.
3. For negative indexes, preserve the SDK's signed-offset mapping.
4. Verify bitmap-extension ownership and `lb_pair` identity before using it.
5. Missing extension inside its required range is a hard error; absence is tolerated only when the official bitmap says the extension is not required.

## 5. HashMap / index-map design

The official quote requires `HashMap<Pubkey, BinArray>` and the adapter preserves that exact shape. The depth walker does not build a second `HashMap<i64, &BinArray>`: it holds a cursor to the current array and scans the tiny bounded set (four by default) only when crossing an array boundary. This avoids a temporary allocation/hash pass on every optimizer depth query while keeping the SDK's required Pubkey-keyed map intact.

The adapter rejects duplicate decoded indexes, wrong parent pools, wrong PDA/index pairs, and snapshot-key mismatches before quote use. A raw byte bitmap is not a replacement for the HashMap: it is an on-chain sparse-index structure; the HashMap is the in-memory quote working set.

## 6. Active-bin and boundary traversal

Traversal starts exactly at `active_id`, then moves by -1 for X->Y or +1 for Y->X. It visits at most `loaded_array_count * 70` bin IDs and stops at the first missing array in the direction. It does not jump across an absent array or infer liquidity from the bitmap alone. Every boundary candidate is later re-quoted by the official SDK against the same immutable snapshot.

`DepthBoundary.cumulative_input` is an upper-bound candidate threshold built from per-bin available output and Q64.64 price with ceiling input rounding. It is not a guarantee of exact executable capacity because fee mode, dynamic fee, transfer-fee extensions, limit-order liquidity and protocol rounding are handled by the official quote path.

## 7. Required tests before live

- Bin IDs around `-141, -140, -71, -70, -1, 0, 69, 70, 139, 140` and correct signed array-index mapping.
- Active bin at both ends of an array, crossing into the next initialized array in both directions.
- Sparse bitmap with an uninitialized gap; traversal must stop/reject rather than jump to a farther initialized array unless the official helper explicitly returns the correct next array set.
- Bitmap-extension positive and negative pages, and the exact `-512/511` boundary transitions.
- Wrong `lb_pair`, wrong PDA for decoded index, duplicate array index, missing array, stale/incoherent slots.
- Quote parity against the pinned Rust `commons` SDK for exact-in amounts that end in the first bin, at a boundary, and across 2+ arrays.
- Dynamic-fee and Token-2022 transfer-fee mints; transfer hooks remain rejected unless full remaining-account semantics are implemented and parity-tested.
- V1 serialized transaction size, loaded-account data, CU and simulation for each supported array count.

## 8. Performance and safety interpretation

Do not increase `max_bin_arrays_per_swap` to maximize apparent depth. More arrays increase account fetch/decode work, message account metas, loaded account bytes and compute. Optimize expected realized value per unit latency/CU, not raw maximum quote size.

The `commons` crate remains pinned to a reviewed commit. SDK upgrades are deliberate compatibility changes: update the pin, compare account layouts/IDL, run differential quote vectors and rebuild transaction account-meta parity before deployment.
