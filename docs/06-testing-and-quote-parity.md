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
  are `ConcentratedTick` (never `ConstantProduct`), so the optimizer cannot apply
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
