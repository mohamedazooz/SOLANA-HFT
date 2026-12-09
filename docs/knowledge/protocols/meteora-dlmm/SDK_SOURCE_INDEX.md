# Pinned `commons` source index (`lb_clmm`)

Evidence class: `VERIFIED_IN_OFFICIAL_SDK`. Retrieval: **2026-12-08**.

**Git pin:** `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1` from
`https://github.com/MeteoraAg/dlmm-sdk`.

**Local checkout (Cargo git cache on this machine):**
`%USERPROFILE%\.cargo\git\checkouts\dlmm-sdk-b7e0ae9abf17c113\1532e54\`

**IDL:** `idls/dlmm.json` (same pin tree). Program id in IDL constants:
`LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo`.

This index is the map agents use before re-reading SDK source. Formulas live in
the numbered KB pages; this file answers *where* in code.

## `commons` Rust modules (quote-critical)

| File | Role |
| --- | --- |
| `commons/src/quote.rs` | `quote_exact_in`, `quote_exact_out`, per-bin swap, fee-in/fee-out, bin walk, `get_bin_array_pubkeys_for_swap` |
| `commons/src/math/price_math.rs` | `get_price_from_id` — Q64.64 price from bin id + `bin_step` |
| `commons/src/math/u64x64_math.rs` | `pow` — bin price ladder |
| `commons/src/math/u128x128_math.rs` | `mul_div`, `mul_shr`, `shl_div` + rounding |
| `commons/src/math/utils.rs` | `safe_mul_shr_cast`, `safe_shl_div_cast`, `safe_mul_div_cast` |
| `commons/src/extensions/lb_pair.rs` | Base/variable/total fee, protocol fee, volatility accumulator updates, `fee_on_input` |
| `commons/src/extensions/bin.rs` | Per-bin reserves and swap consumption |
| `commons/src/extensions/bin_array.rs` | Bin array layout, bin lookup by id |
| `commons/src/extensions/bin_array_bitmap.rs` | Initialized-bin bitmap traversal |
| `commons/src/pda.rs` | All lb_clmm PDAs (pair, bin array, reserve, oracle, position, bitmap extension, presets) |
| `commons/src/token_2022.rs` | Transfer-fee include/exclude helpers used inside quotes |
| `commons/src/conversions/collect_fee_mode.rs` | `InputOnly`, `OnlyY` only |
| `commons/src/constants.rs` | Fee caps, precision denominators |
| `commons/src/typedefs.rs` | `SwapResult`, `BinQuoteResult` |
| `commons/src/seeds.rs` | PDA seed literals |
| `commons/src/account_filters.rs` | RPC filters for positions / limit orders |
| `commons/src/lib.rs` | `pod_read_unaligned_skip_disc` account decode helper |

## Entry points (symbols)

| Symbol | File | Used for |
| --- | --- | --- |
| `quote_exact_in` | `quote.rs` | SOLANA-HFT adapter quotes (via `commons`) |
| `quote_exact_out` | `quote.rs` | Exact-out if exposed later |
| `get_price_from_id` | `math/price_math.rs` | Spot bin price |
| `LbPair::get_total_fee` / `compute_fee` / `update_volatility_accumulator` | `extensions/lb_pair.rs` | Dynamic fees during swap |
| `get_bin_array_pubkeys_for_swap` | `quote.rs` | Account list for swap ix |
| `derive_bin_array_pda` | `pda.rs` | Subscription / quote account keys |

## Integration tests and fixtures (same pin)

| Path | Role |
| --- | --- |
| `commons/tests/integration/test_swap.rs` | Swap quote integration (may need `artifacts/lb_clmm.so`) |
| `commons/tests/integration/test_swap_token2022.rs` | Token-2022 swap path |
| `commons/tests/fixtures/<pool>/` | Historical account `.bin` snapshots for quotes |

## TypeScript mirror (cross-check only — not executed in this repo)

| Path | Mirrors |
| --- | --- |
| `ts-client/src/dlmm/helpers/math.ts` | Price / amount math |
| `ts-client/src/dlmm/helpers/fee.ts` | Fee rates |
| `ts-client/src/dlmm/helpers/bin.ts`, `binArray.ts` | Bin traversal |
| `ts-client/src/dlmm/helpers/u64xu64_math.ts` | Fixed-point pow |
| `ts-client/src/dlmm/idl/idl.json` | Same program as `idls/dlmm.json` |

Prefer `commons` for executable parity with `arb-meteora-dlmm`. Use TS when comparing
docs examples from `docs.meteora.ag`.

## Not in this pin tree

- On-chain `lb_clmm` program Rust source.
- Nothing else relevant is missing: the pin ships `artifacts/lb_clmm.so`
  (2,078,488 bytes, SHA-256
  `2BBC929A4D7FBE8E8266BAE88CD9F4D5DA6DB42719326C2E24A58244C6A6D77B`),
  `artifacts/token_2022.so`, `artifacts/transfer_hook_counter.so`, and
  `commons/tests/artifacts/lb_clmm_prod.so` (SHA-256 `942F609D…`). Copies in
  `crates/arb-meteora-dlmm/tests/fixtures/artifacts/` match upstream byte for
  byte.

See [`OPEN_QUESTIONS.md`](OPEN_QUESTIONS.md) item 1.