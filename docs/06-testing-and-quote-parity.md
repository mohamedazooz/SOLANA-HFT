# Testing and Quote Parity

Every fixture records cluster, capture slot, pool and account pubkeys, owners, data hashes, mint decimals/extensions, SDK commit and timestamp.

For identical account bytes and input amount compare:
1. Rust Meteora `commons` quote.
2. Official Meteora TypeScript SDK quote.
3. On-chain simulation result where a suitable harness exists.

Compare consumed input, output, fee breakdown, protocol fee, traversed bins, required arrays and partial-fill behavior.

Test both directions, multiple BinArrays, bitmap extension, missing arrays, zero liquidity, disabled pool, dynamic fee changes, Token-2022 transfer fees/hooks, rounding boundaries, and two-pool output chaining.

Atomicity tests must force leg 2 failure and verify prior state changes do not persist. Test missing repay, wrong repay amount, wrong instruction index and one-raw-unit shortfall.
