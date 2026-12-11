# DLMM Pro — SOLANA-HFT Integration Notes

**Status:** engineering integration checklist derived from the four official DLMM Pro documentation captures. This is not a verified implementation or a profitability claim.

## Captured primary sources
- Formulas: https://docs.meteora.ag/core-products/dlmm-pro/formulas
- Rust library: https://docs.meteora.ag/developer-guides/dlmm-pro/rust-integration/library
- Program events: https://docs.meteora.ag/developer-guides/dlmm-pro/program/events
- TypeScript SDK reference: https://docs.meteora.ag/developer-guides/dlmm-pro/typescript-sdk/reference

## What is documented by the captured pages
- The formula reference covers tick prices, liquidity and token amounts, fee schedules, dynamic fees, fee splitting, limit-order proceeds and rewards.
- The Rust integration page describes the dlmm-pro-commons crate for account parsing, tick-array selection and exact-in swap quotes using program-aligned math.
- The events reference documents emitted pool, swap, position, limit-order and reward events, including fields/types and transaction decoding.
- The TypeScript SDK reference enumerates DlmmProClient services, pure helpers, program IDs, enums, constants and errors.

## Critical product boundary
Do not treat DLMM Pro as a drop-in replacement for classic DLMM. Keep separate protocol adapters and explicit versioned schemas for:
- program IDs and account discriminators/layouts;
- tick and tick-array representation/selection;
- quote math and rounding;
- fee schedules, dynamic-fee state and fee split;
- instruction account metas and transaction construction;
- event discriminators and payload decoding;
- SDK/crate versions and error mappings.

No shared parser or quote implementation should be enabled until a field-by-field compatibility test proves equivalence.

## Suggested adapter contract for the HFT scanner
The protocol adapter should expose a normalized quote while preserving raw protocol data for audit:
- pool identity, mint ordering and token decimals;
- source slot/context and account write versions;
- required account set and missing-account diagnostics;
- input amount, gross output, net output and rounding direction;
- pool base fee, dynamic fee, protocol/fund/partner allocations where applicable;
- Token-2022 transfer fees as separate input/output ledger entries;
- price before/after, execution price, price impact and crossed tick arrays;
- compute estimate and exact instruction/account requirements;
- quote validity conditions and stale-state rejection reason.

The above is an HFT integration contract, not a claim that every field is exported directly by the SDK. Map each field to a source-backed accessor and mark unavailable fields explicitly.

## Quote and execution validation gates
1. Pin the exact dlmm-pro-commons crate, TypeScript SDK package and program deployment version.
2. Capture a single immutable account snapshot with its context slot; reject mixed-slot or incomplete account bundles.
3. Use the Rust program-aligned exact-in quote path as the reference implementation; compare any optimized quote path against it.
4. Test all tick-array boundary directions, absent arrays, empty arrays, sparse liquidity and multi-array traversal.
5. Validate tick price and token amount calculations against integer/fixed-point source code, including floor/ceil behavior and decimal scaling.
6. Reconcile base/dynamic fees and fee allocations independently; prove no fee is omitted or deducted twice.
7. Decode swap and pool events from known transactions and reconcile them to pre/post account state and quote outputs.
8. Compare quote output to transaction simulation, then to confirmed Devnet execution. A quote alone is not execution proof.
9. Record CU, priority fee, Jito tip, account count, packet size and all transfer/pool fees in the route ledger.
10. Keep DLMM Pro discovery and quote evaluation off-chain; use atomic on-chain execution only after the route's account and instruction constraints are proven.

## Integration decision
Implement DLMM Pro as its own adapter behind the scanner's normalized protocol interface. Do not merge it into classic DLMM parsing or math merely to reduce code duplication. Share only generic primitives that are independently tested (fixed-point utilities, token transfer-fee accounting, slot-aware snapshots and ledger types).

## Evidence and limitations
- Source class: official Meteora documentation captures listed above.
- The captured pages do not by themselves prove the deployed program version, exact on-chain account layout for every deployment, or runtime compatibility with the current SOLANA-HFT branch.
- Program IDL/source pinning, Devnet pool selection, live swap simulation and confirmed transaction tests remain pending.


## Rust dependency compatibility boundary
The pinned `dlmm-pro-commons 0.1.1` workspace declares Anchor `1.0.2` and resolves Anchor `1.1.2` under the current lock resolution; its Solana/Agave dependency graph is on the `4.1.x` line. Its dev tests pin `litesvm 0.15.2` and `litesvm-token 0.15.2`, with `solana-transaction-context >=4.1.1,<4.2` because that LiteSVM release does not compile against Agave 4.2.1. This dependency graph must be isolated from the main SOLANA-HFT workspace until the latter's Anchor/Solana versions are checked. Do not force a global dependency upgrade or downgrade merely to import the commons crate.
