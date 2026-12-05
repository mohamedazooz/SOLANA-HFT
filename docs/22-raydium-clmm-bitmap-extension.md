# Raydium CLMM TickArrayBitmapExtension Discovery and Swap Walk

## Status

Implementation under review on branch `fix/raydium-clmm-bitmap-extension-2026-12-04`.
This note records the verified source behavior and the local Rust changes. It does
not claim SDK parity or Devnet success until the corresponding harnesses complete.

## Root cause

Two independent defects were found in the Rust CLMM path:

1. `RaydiumClmmAdapter::discover_account_keys` tried to enumerate directional
   TickArrays before returning the Extension PDA as an optional key. The initial
   bootstrap view commonly contains the PoolState but not the extension. If
   discovery crossed into the extension range, it returned
   `swap walk requires the tick-array bitmap extension` before the caller could
   fetch the PDA. This created a discovery/fetch deadlock.
2. `next_initialized_tick_array_start_with_ext` discarded the default-bitmap
   boundary cursor when no bit was found. Raydium's on-chain PoolState advances
   the cursor to the edge of the default bitmap before scanning the extension.
   The Rust port instead passed the previous in-range tick (for example -1,800)
   to the extension, which correctly rejected it as outside the extension's
   domain.

## Official account identity

- CLMM program used by the Devnet parity harness: `DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH`.
- PDA seeds: UTF-8 `pool_tick_array_bitmap_extension`, followed by the PoolState
  public key bytes, derived under the CLMM program ID.
- The existing `derive_bitmap_extension_pda` implementation already used these
  exact seeds and the configured CLMM program ID.
- The account layout is Anchor discriminator (8 bytes), `pool_id` (32 bytes),
  positive bitmap (14 × 64 bytes), negative bitmap (14 × 64 bytes): 1,832 bytes.
- The decoder verifies the discriminator, the CLMM owner, and that decoded
  `pool_id` equals the requested PoolState. Invalid data is rejected.

Official references:
- https://github.com/raydium-io/raydium-clmm/blob/master/programs/amm/src/states/pool.rs
- https://github.com/raydium-io/raydium-clmm/blob/master/programs/amm/src/libraries/tick_array_bit_map.rs
- https://github.com/raydium-io/raydium-clmm/blob/master/programs/amm/src/instructions/swap_v2.rs
- https://docs.raydium.io/products/clmm/accounts

## Correct account lifecycle

1. Bootstrap contains PoolState and the base accounts needed to decode it.
2. Derive Extension PDA from `pool_tick_array_bitmap_extension` + PoolState PDA
   under the CLMM program ID.
3. Attempt directional TickArray discovery against the default bitmap.
4. If discovery reaches the extension range but no extension snapshot is in the
   view, return the Extension PDA as optional and defer only extension-dependent
   TickArray enumeration. The caller fetches it with the same account-fetch
   round as the other newly discovered keys.
5. Re-run discovery against the enriched coherent view. If the Extension exists,
   validate owner/discriminator/pool identity and enumerate the extension
   bitmaps. If it does not exist and the swap genuinely requires it, quote
   remains rejected; absence is never replaced with a synthetic zero bitmap.
6. Quote uses only the immutable snapshot view. Its slot-coherence check and
   account provenance digest guard remain authoritative.
7. Transaction building includes the extension only when it was present in the
   successful quote snapshot, before the walk-order TickArray remaining accounts.

## Default-to-extension transition

For tick spacing below 15, the default bitmap may not cover the entire legal
tick range. When no initialized array is found in the default bitmap, the
on-chain algorithm moves the cursor to the default bitmap edge:
- zero-for-one: `-tick_spacing * TICK_ARRAY_SIZE * 512`
- one-for-zero: `tick_spacing * TICK_ARRAY_SIZE * 512 - tick_spacing * TICK_ARRAY_SIZE`

The extension search then advances one TickArray beyond that edge. Passing the
old in-range cursor is incorrect and produces an extension-boundary error.
For tick spacing >= 15, Raydium's default bitmap spans the full legal tick
range and the direction is exhausted without requiring an extension.

## Files changed

- `crates/arb-raydium/src/clmm.rs`: defer extension-dependent discovery when
  the Extension PDA has not yet been fetched; preserve it as an optional fetch
  target. Decode/owner/pool checks are unchanged and remain strict.
- `crates/arb-raydium/src/clmm_math.rs`: move the search cursor to the exact
  default bitmap boundary before consulting the extension.
- `docs/01-architecture.md`, `docs/06-testing-and-quote-parity.md`,
  `docs/roadmap/phase-plan.md`: integration and test-plan updates.

## Fetching, slots, and WebSocket behavior

The bot's existing `RpcFetcher::get_multiple` uses
`get_multiple_accounts_with_commitment` and stamps returned snapshots with the
single RPC context slot. Discovery's optional keys are already merged into the
scanner's batched account request and into the engine's tracked-key set. Once
the Extension PDA is discovered, it is therefore fetched in the existing batch
and can be subscribed through the existing account-update path. No per-TickArray
RPC loop or new blocking WebSocket path was introduced.

A missing account is represented by absence from the snapshot view, not a fake
account. The quote walk fails when its direction/geometry requires the
extension. Account data from mixed slots remains rejected by snapshot coherence.

## SDK parity and limitations

The Rust workspace does not depend on a Raydium Rust SDK crate: it contains a
source-pinned port of Raydium CLMM logic in `arb-raydium`. The JavaScript
reference harness uses `@raydium-io/raydium-sdk-v2` and reports the installed
SDK package version at runtime. The SDK package was not resolvable in the local
Node environment during initial inspection, so do not claim parity until its
dependency is made available and both harnesses run against the same Devnet
pool state, slot, TickArrays, Clock, amount and direction.

The existing Rust test fixtures are deterministic unit fixtures, not evidence
of live-chain state. Live Devnet fixtures, parity deltas, RPC request counts and
simulation evidence must be recorded separately. No Mainnet transactions are
part of this task.

## Test matrix

- Default bitmap only, both directions.
- Extension fetched on the second discovery pass.
- Extension PDA missing while discovery needs it (deferred discovery, then quote
  rejection if the path truly requires it).
- Extension owner, discriminator and embedded pool identity validation.
- Extension positive and negative bitmap boundary traversal.
- Multiple TickArrays in walk order.
- Slot coherence and quote-to-build digest drift.
- Workspace regression checks and Devnet SDK differential run.

## Known limitations until measured

- Exact live Devnet pool/slot and SDK V2 package version still need to be
  captured by the parity run.
- No measured RPC round-trip reduction or WebSocket race/fault injection is
  claimed by this document.
- No transaction is sent to Mainnet.


## Devnet evidence captured (2026-12-04)

A real Devnet Extension account was captured and committed as
`crates/arb-raydium/tests/fixtures/raydium_devnet_pool2_bitmap_extension.bin`:

- Pool: `2FykG8wneJaep7cx3vurqWTKYp7mUXtHiAQfqcu3xRfq`
- Extension PDA: `EST8xJ95pY8RD4a7CRjGmyJ9vsh3UkUHNRJZDGXtEtvC`
- Owner: Devnet CLMM program `DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH`
- Context slot: `529433751`
- Size: 1,832 bytes; discriminator: `3c9624db61808b99`
- Both extension bitmaps are empty in this captured account. The test therefore
  proves real PDA/account decoding and pool binding, not an initialized
  extension-TickArray swap traversal.

## Devnet SDK V2 differential run

The SDK harness was run with `@raydium-io/raydium-sdk-v2` version
`0.2.87-alpha` against two Devnet CLMM pools. The SDK and Rust runs were taken
at different RPC context slots (pool 1: SDK 529432188 / Rust 529432993;
pool 2: SDK 529432201 / Rust 529433000), so this is not an exact same-slot
comparison. Shared pool, extension, and TickArray account digests matched; the
Clock sysvar was excluded from digest equality because it changes every slot.

Observed differential summary:
- Amount Out: 14/14 non-zero SDK quotes matched Rust exactly (tolerance <= 1 raw unit).
- Rust traversed TickArray sequence: 14/14 were ordered subsequences of the
  SDK's remaining TickArray list. SDK deliberately includes extra arrays for
  execution; the Extension PDA is a separate fixed account, not a TickArray
  remaining account.
- SDK fee: only 3/14 fee values matched. The SDK harness returned zero for
  11 quotes while Rust computed non-zero trade fees; the SDK emitted
  `Raydium_parseBigNumberish` errors for numeric fee values. This is an SDK
  harness/reference discrepancy that must be resolved before declaring fee
  parity.
- The two Devnet pools had real Extension PDAs present, but their current
  ticks were inside the default bitmap range; they do not prove a live walk
  crossing into a non-empty Extension bitmap.

The parity comparison is intentionally marked failed until the fee field is
reconciled and a shared immutable same-slot account snapshot is used. Do not
interpret matching output amounts alone as full SDK parity. The generated
comparison output is in the local ignored `target/raydium-parity-comparison.json`
file and is not committed as a stable fixture.


## Remaining parity gates

The current differential harness does not yet expose enough structured Rust
quote diagnostics to compare execution price, price impact, and the exact
next-initialized-tick transition. Those metrics are therefore **not verified**.
The runs also use different context slots; matching account digests reduce
state-drift risk but do not satisfy the requested same-slot condition. Keep
this task open until a shared immutable account snapshot feeds both engines,
the SDK fee output is reconciled, and the three missing metrics are compared.

## Follow-up: raw SDK fee extraction (2026-12-04)

The earlier 3/14 fee result above was caused by reading the formatted wrapper
field as the canonical fee. In SDK V2 `0.2.87-alpha`,
`PoolUtils.computeAmountOutFormat(...).fee.raw` returned zero for 12 eligible
quotes in this run, while the lower-level
`PoolUtils.computeAmountOut(...).fee` returned the non-zero raw BN fee. The
harness now uses the latter as the canonical SDK trade-fee field and retains
`sdkFormattedFeeRaw` only as a diagnostic. It also records the pool's
`tradeFeeRate`, `protocolFeeRate`, `fundFeeRate`, `feeOn`, execution price,
`executionPriceX64`, price impact, and Token-2022 transfer-fee components.

Corrected run summary:
- SDK package: `0.2.87-alpha`.
- Eligible quotes: 14; skipped: 2 (zero-output quotes).
- Amount Out: 14/14 matched Rust within 1 raw unit.
- Gross CLMM trade fee: 14/14 matched Rust within 1 raw unit.
- TickArray account ordering and traversed sequence: 14/14 matched under the
  existing ordered-subsequence rule.
- Dynamic-fee-enabled quote matches: 14/14.
- The formatted `TokenAmount` fee wrapper was zero while the raw BN fee was
  non-zero in 12 quote rows; this is why the wrapper is not used for parity.
- Pool 1 SDK/Rust slots: 529440587 / 529440671; pool 2: 529440611 / 529440679.
  Shared account digests matched (5 and 4 shared non-Clock accounts
  respectively), but the slots are not identical. This is not yet a shared
  immutable same-slot snapshot.

The SDK harness now emits execution price and price impact, but the Rust harness
still does not emit matching structured fields. Neither harness currently
emits a directly comparable next-initialized-tick field. These metrics remain
open. The two pools still do not establish a swap crossing into a non-empty
Extension bitmap. No WebSocket update-race test or transaction simulation was
performed in this follow-up.

Latest fee extraction verification (same run pair): SDK/Rust slots were
529441229/529441425 for pool 1 and 529441263/529441461 for pool 2. Account
digests still matched for the shared non-Clock accounts (5 and 4 respectively),
but these independent RPC reads are not a same-slot snapshot.
