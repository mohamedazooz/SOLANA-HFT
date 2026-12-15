# Meteora DLMM <-> Raydium CPMM: Cross-DEX Atomic Route

## Status and code map

The current workspace already has the main building blocks for this route. Do
not duplicate the quote engine or introduce another network client.

| Concern | Implementation |
|---|---|
| DLMM quote and `swap2` instruction | `crates/arb-meteora-dlmm` using pinned Meteora `commons` |
| Raydium CPMM state, fee model, quote and swap instruction | `crates/arb-raydium/src/cpmm.rs` |
| Dispatch by pool-account owner | `crates/arb-protocol-interface/src/router.rs::MultiDexRouter` |
| Cross-pool mint/direction validation and quote chaining | `crates/arb-strategy/src/lib.rs::evaluate_loop` |
| Bounded input sizing and exact quote re-evaluation | `crates/arb-strategy/src/optimizer.rs` |
| Kamino borrow -> DEX swap A -> DEX swap B -> repay | `crates/arb-tx/src/lib.rs::compose_flash_arb` |
| Transaction v1 compile, sign, size and resource checks | `crates/arb-tx/src/lib.rs::seal_message_v1` |
| Live adapter registration | `apps/bot/src/main.rs` |

The DLMM adapter pins Meteora `commons` 0.3.3 at commit
`1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1`; that revision includes limit-order
liquidity in `quote_exact_in`. The bot registers Meteora DLMM, Meteora DAMM v2,
Raydium CPMM and Raydium CLMM in one `MultiDexRouter`. The router selects an adapter using the owner
program of each pool account in the coherent snapshot. Pool A can therefore
be Meteora DLMM while pool B is Raydium CPMM, in either direction.

## Route construction

1. Configure `pool_a` and `pool_b` as the two pool addresses in one loop, and
   set `loan_mint` to the common asset supplied by the flash loan.
2. The engine reads both pool mint pairs and validates the topology
   `loan_mint -> intermediate_mint -> loan_mint`.
3. Each adapter discovers its own accounts. DLMM contributes the `LbPair`,
   reserves, mints, oracle, bitmap extension when present and direction-specific
   BinArrays. CPMM contributes pool state, AMM config, mints, vaults and the
   observation account.
4. The state layer builds one coherent, freshness-checked snapshot. Adapters
   never perform network I/O or silently fall back to stale state.
5. The exact-in quote from leg A is passed as the actual input amount to leg B.
   Profit is calculated from closing loan-mint output less exact Kamino
   repayment and conservatively valued network/priority/tip costs.

## Quote and fee correctness

- DLMM quoting uses pinned `commons::quote::quote_exact_in` with the snapshot's
  current Clock, active pair, BinArrays, bitmap extension and mint accounts.
  This covers base/variable fees, bin traversal, limit-order liquidity and
  supported Token-2022 transfer fees. Active transfer hooks remain a hard rejection; a fully revoked hook is inert
  until their account metas are implemented end-to-end.
- Raydium CPMM decodes current pool and AMM config and applies the complete fee
  model: trade fee, protocol/fund shares, optional creator fee, and the pool's
  creator-fee input/output-side setting. Vault balances exclude accrued
  protocol/fund/creator fee buckets as the deployed program does.
- Never substitute a generic 25 bps CPMM fee or assume every Raydium pool has
  creator fees disabled. Missing/unsupported fee state rejects the quote.
- Token-2022 transfer fees are accounted for at both input and output. Unknown
  transfer-altering extensions are rejected rather than guessed.
- Quotes and swap instructions use the same account digests. Any view drift
  between quote and instruction build is a hard rejection.

## Sizing and search policy

The current closed-form CPMM x single-bin DLMM model is only applicable when
leg A is the ConstantProduct pool and leg B is the SingleBinLadder. In that
orientation it is an advisory warm start only, not the final quote. When the
route is DLMM first and CPMM second (as in the example buy-DLMM/sell-AMM), the
current code deliberately falls back to the bounded numeric optimizer; do not
reuse the opposite-direction formula by swapping variables.
The optimizer evaluates candidate sizes with both protocol-exact quotes,
applies depth and notional bounds, memoizes candidates, and locally refines
around the best feasible candidate.

Do not blindly replace this with ternary/golden-section search: integer quotes
contain bin-boundary changes, per-bin rounding, dynamic-fee changes and
liquidity exhaustion. A unimodality/concavity proof is required before a
one-dimensional ternary search can be treated as globally reliable. Any
optimizer result is re-evaluated at the selected amount on the same snapshot
before transaction construction.

## Atomic execution and on-chain profit floor

The current route uses one atomic Solana transaction:

`[optional Jito tip] -> Kamino flash borrow -> swap leg 1 -> ... -> swap leg N -> Kamino flash repay`

(`compose_flash_arb` for the 2-swap workflow, `compose_multi_hop_flash_arb`
for 3..=6-hop routes through the same Kamino flash-borrow/repay sandwich.)

This avoids a custom wrapper program for the flash-loan swap
workflow. If any swap's `min_amount_out` or the Kamino repayment fails, the
transaction's state changes revert. A Jito bundle is not a profit guarantee
and does not replace on-chain swap constraints.

The closing leg's `min_amount_out` must be at least:

`total_repayment + external_costs_valued_in_loan_mint + min_net_profit_raw`

The engine derives external-cost valuation from the evaluated plan's exact
`gross_profit_raw - net_profit_raw` ledger. This makes the configured net
profit hurdle an execution-time guard, not merely an off-chain pre-submit
check. The final compiled transaction must still be simulated.

A custom Anchor/Pinocchio CPI wrapper is a separate future option if the bot
needs internal balance-delta assertions, reduced client instruction assembly,
or route-specific wrapper behavior. It must not be treated as deployed until
built, audited, deployed and pinned to a verified program ID.

## Transaction v1 / 4096-byte rules

- Build v1 messages using the Solana 4.x message/transaction crates.
- The serialized envelope, including signatures, is capped at 4,096 bytes.
- The current runtime account cap is 64 inline addresses. Do not assume the
  proposed 96-account SIMD-0596 limit; reject instead of dropping accounts.
- Transaction v1 does not support Address Lookup Tables. Do not attach ALTs
  or retain any Legacy/V0 fallback path; the builder and dispatcher accept V1
  envelopes only, and routes exceeding 64 inline addresses are rejected.
- **Jito routing is size- and route-aware:** V1 transactions up to 1,232 bytes
  retain the existing Block Engine `sendBundle` path. A V1 transaction from
  1,233 through 4,096 bytes is sent through the separately allowlisted BAM DBI
  JSON-RPC endpoint using its own `x-jito-auth` UUID (`JITO_DBI_URL` and
  `JITO_DBI_UUID`). Every non-V1 envelope and every envelope above 4,096 bytes
  is rejected before network I/O. DBI serves BAM leader slots only;
  its ingress acknowledgement is not proof of landing, so confirm each
  transaction signature with the configured Solana RPC. If DBI credentials are
  absent, large Jito-bundle dispatch fails closed. With Jito bundles disabled,
  the signed v1 transaction uses regular Solana RPC `sendTransaction` with
  base64 and no Jito-only tip instruction.
- Put compute-unit limit, loaded-accounts-data limit and total priority fee in
  the v1 message `TransactionConfig`. Priority fee is total lamports, not
  micro-lamports per CU. Required resource limits must be explicit.
- Serialize V1 transactions as base64 only for RPC and Jito transport; base58 is not an accepted transaction encoding.
- Transaction-reading RPC calls (`getTransaction`, `getBlock`, `blockSubscribe`)
  must opt in with `maxSupportedTransactionVersion: 1`. Do not add that
  read-response option to `simulateTransaction` or `sendTransaction`; those
  methods need base64 encoding for v1 envelopes larger than 1,232 bytes.
- 4,096 bytes does not remove compute, loaded-data, account-lock,
  instruction-trace or signature limits.

## Acceptance gates

1. DLMM and Raydium CPMM fixture quote tests pass independently.
2. A mixed-owner router test proves each pool dispatches to its own adapter.
3. A two-pool route fixture proves both directions and mint topology.
4. Quote-to-instruction digest parity holds for both legs.
5. Token-2022 transfer-fee and unsupported-hook cases are covered.
6. Final v1 transaction stays within 4,096 bytes and 64 addresses and sets
   resource config fields explicitly.
7. Final swap min-out covers repayment, external costs and minimum net profit.
8. Final transaction simulation succeeds; live submission remains disabled
   until production gates and human approval are complete.
