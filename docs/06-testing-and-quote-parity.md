# Testing and Quote Parity

Every fixture records cluster, capture slot, pool and account pubkeys, owners, data hashes, mint decimals/extensions, SDK commit and timestamp.

For identical account bytes and input amount compare:
1. Rust Meteora `commons` quote.
2. Official Meteora TypeScript SDK quote.
3. On-chain simulation result where a suitable harness exists.

Compare consumed input, output, fee breakdown, protocol fee, traversed bins, required arrays and partial-fill behavior.

Test both directions, multiple BinArrays, bitmap extension, missing arrays, zero liquidity, disabled pool, dynamic fee changes, Token-2022 transfer fees/hooks, rounding boundaries, and two-pool output chaining.

Atomicity tests must force leg 2 failure and verify prior state changes do not persist. Test missing repay, wrong repay amount, wrong instruction index and one-raw-unit shortfall.

## Audit corrections (math & protocol parity)

The following behaviors were corrected and are locked by regression tests:

- **arb-math U256 division** (`div_256_by_128`): the restoring-division inner loop
  now captures the carry out of the 128-bit remainder before doubling, so divisors
  `> 2^127` no longer silently drop the top bit. Invariant `n = q*d + r`, `r < d`
  is asserted for divisors near `2^127` and `2^128 - 1`.
- **KLend fee rounding** (`round_sf60` / `mul_sf60_round`): ties now round
  **away from zero** to match the on-chain `fixed::U68F60::round` used by
  `ReserveFees::calculate_fees` (previously ties-to-even). Cross-checked against
  the real `fixed` crate, including exact-halfway cases.
- **DAMM v2 reverse marginal rate** (`depth_from_state`): with
  `price = sqrt_price^2 = P * 2^128`, A→B returns `P` and B→A returns `1/P`
  (previously B→A carried a spurious `2^64` factor). Reverse consistency
  `rate_a * rate_b = 1` is asserted across prices above/below 1.
- **DAMM v2 pool mechanism** (`mechanism`): classified from decoded
  `collect_fee_mode` — compounding pools are `ConstantProduct`, all other modes
  are `ConcentratedRange` (never `ConstantProduct`), so the optimizer cannot apply
  the CPMM closed form to a concentrated pool.
- **DAMM v2 RateLimiter fee mode**: rejected explicitly (the dynamic rate limiter
  depends on historical volume + the current instruction sysvar, which is not
  reconstructed). Pools using it are never quoted with a flat cliff fee.
- **Raydium CPMM/CLMM fee accounting**: `ProtocolQuote::fee` now carries the LP
  portion only and `protocol_fee` the protocol+fund portion, so the fee ledger no
  longer double-counts protocol/fund fees (consistent with the DAMM v2 adapter).
- **Account discovery convergence** (`Engine::build_view`): discovery/fetch now
  loops to a key-set fixpoint (bounded by `MAX_DISCOVERY_ROUNDS`), rejecting the
  loop if the working set never converges, instead of a fixed two rounds that
  could quote on partial pool state.

### Second-pass audit additions

- **Raydium CPMM creator fee**: `ProtocolQuote` now carries `creator_fee` and
  `creator_fee_on_output`, and `FeeComponent` gains `DexCreatorFee`. The creator
  fee is disjoint from the trade/protocol/fund split (on input it is carved out
  of the total fee before that split, in input-mint units; on output it is
  deducted from the swapped output, in output-mint units). The fee ledger
  attributes it to the mint that actually bears it, so it is neither omitted nor
  double-counted and net PnL is unchanged. Locked by tests covering on/off,
  input/output, both directions, rounding boundaries and exact vault-delta
  reconciliation.
- **Raydium CLMM reconciliation**: a test asserts
  `lp_fee + protocol_fee + fund_fee == trade_fee`, proving the reported ledger
  equals the total deducted with no missing or duplicated units.
- **DAMM v2 mechanism classification**: every `CollectFeeMode` variant is
  classified from decoded state; malformed/undecodable state resolves to
  `Unknown` (never `ConstantProduct`). New tests cover the only-B mode and
  malformed state.
- **DAMM v2 marginal rate extremes**: tests pin A→B / B→A rates at the largest
  and smallest prices where both directions are representable, and document the
  B→A underflow boundary (`P > 2^64` reports unknown rather than a wrong value).
- **arb-math U256 oracle**: `tests/u256_oracle.rs` cross-checks
  `u256_div_rem_u128` and mul/div composition against an independent base-2^64
  long-division reference (a different algorithm from the implementation), never
  using the code under test to produce expectations.

- **Account discovery** (`Engine::build_view`): new `discovery_tests` cover
  multiple discovery rounds converging on the revealed account, missing required
  accounts rejecting, missing optional accounts tolerated, non-converging sets
  rejected, and stale / slot-incoherent snapshots rejected.

Remaining limitations (unchanged): no independent on-chain / SDK differential
parity and no transaction simulation have been run; `ARB_LIVE=0`; not merged.
