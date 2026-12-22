# Validation test vectors

Evidence for reproducible quotes against real account layouts (not synthetic
`zeroed()` fixtures).

## Vector `sdk-spl-test-pair-etad`

| Field | Value |
| --- | --- |
| **Class** | `VERIFIED_IN_OFFICIAL_SDK` (historical bytes) + one bin array from `VERIFIED_ON_CHAIN` RPC |
| **Pool (`LbPair`)** | `EtAdVRLFH22rjWh3mcUasKFF27WtHhsaCvK27tPFFWig` |
| **SDK provenance** | `MeteoraAg/dlmm-sdk` `1532e54` — `commons/tests/integration/test_swap.rs` |
| **On-disk path** | `crates/arb-meteora-dlmm/tests/fixtures/sdk_mainnet/EtAdVRLFH22rjWh3mcUasKFF27WtHhsaCvK27tPFFWig/` |
| **Manifest** | `manifest.json` in that directory |
| **Rust test** | `crates/arb-meteora-dlmm/tests/sdk_historical_vector.rs` |

### Accounts in the vector

| Role | Pubkey | File |
| --- | --- | --- |
| LbPair | `EtAdVRLFH22rjWh3mcUasKFF27WtHhsaCvK27tPFFWig` | `lb_pair.bin` |
| Bin array 1 | `5Sm2ecMeqohRkNpFJPWSqHL1BkA7AEW4ck8TmdF1gD4t` | `bin_array_1.bin` |
| Bin array 2 | `E6gur9Jw8675DCR7GpJVhoSrkruRgt8EdEVqLAc5RLUt` | `bin_array_2.bin` |
| Bin array 3 | `DTMpP9nUdBvJurud1QDKCD1vNpEe8i43ZmZ84NaMBacK` | `bin_array_3.bin` (mainnet fetch 2026-12-08; required by adapter bin walk) |
| Token X mint | `Df6yfrKC8kZE3KNkrHERKzAetSxbrWeniQfyJY4Jpump` | `token_x_mint.bin` |
| Token Y mint | WSOL | synthesized 82-byte classic mint (decimals 9) |
| Oracle / reserves | see manifest | `oracle.bin`, `reserve_*.bin` |

### Quote case `y_to_x_exact_in_100k`

Matches SDK integration `test_swap` direction (`swap_for_y = false`).

| Input | Value |
| --- | --- |
| `amount_in` | `100_000` (raw Y / WSOL side) |
| `swap_for_y` | `false` |
| Clock | slot `100`, epoch `0`, unix `1_700_000_000` |

**`commons::quote_exact_in` @ pinned rev (observed 2026-12-08):**

| Field | Raw units |
| --- | --- |
| `amount_out` | `68_323` |
| `fee` | `1_047` |
| `protocol_fee` | `0` |

**Adapter:** `MeteoraDlmmAdapter::mainnet_with_bin_array_cap(8, 4)` — `amount_out`, fee
split must match `commons` (see test).

### Limitations

- Not a same-slot bundle: `bin_array_3` was fetched later so the adapter could load the
  bitmap walk; lb_pair / bin1 / bin2 are SDK-historical snapshots.
- **`simulateTransaction` not run** — quote parity only, not execution proof.
- Refresh live bytes: `python crates/arb-meteora-dlmm/tests/fixtures/scripts/fetch_live_pool_vector.py`
  (uses `RPC_HTTP_URL` or public mainnet).

## Vector `same_slot_etad` (canonical CI bundle)

| Field | Value |
| --- | --- |
| **Class** | `VERIFIED_IN_OFFICIAL_SDK` — single coherent SDK fixture set |
| **Path** | `crates/arb-meteora-dlmm/tests/fixtures/same_slot_etad/` |
| **Pointer** | `tests/fixtures/CANONICAL_VECTOR.txt` → `same_slot_etad` |
| **Rust test** | `live_same_slot_bundle_commons_quote_is_recorded_adapter_rejects_clock_behind_pair` |

All snapshots use one logical `slot` (`100`) in `SnapshotView`. The recorded
`commons` quote matches `sdk_historical_vector` (`amount_out = 68_323`,
`fee = 1_047`). The adapter does not quote this bundle: `block_time_unix`
1_700_000_000 is behind the captured pair's `last_update_timestamp`.

## Live RPC fetch (drift / refresh)

| Field | Value |
| --- | --- |
| **Script** | `tests/fixtures/scripts/fetch_live_pool_vector.py` (needs RPC; expands bin arrays via `list_swap_bin_arrays` example) |
| **Example** | `cargo run -p arb-meteora-dlmm --example list_swap_bin_arrays -- …` |
| **Archived pull** | `live_mainnet/slot-479042184/` — `VERIFIED_ON_CHAIN` at fetch; pool later showed **out of liquidity** for Y→X 100k |

The archived bundle is at slot `479042184`, while `same_slot_etad` is a historical SDK fixture at logical slot `100`; byte drift between these different slots is expected as pool state changes. `diff_vector_drift.py` now treats different recorded slots as informational and fails only when two manifests claim the same slot but their `lb_pair.bin` bytes differ. Re-fetch with operator RPC when a new coherent same-slot vector is required.