# Opportunity discovery and gated execution plan

**Status date:** 2026-12-20. This is the locked plan after the Mainnet
measurement in [`reports/MAINNET-LIVE-MEASUREMENT-2026-12-20.md`](reports/MAINNET-LIVE-MEASUREMENT-2026-12-20.md).
It does not authorize live submission by itself.

The 2026-12-20 Mainnet loops returned less than repayment (`1024` WSOL in,
`1003` out). Lowering `MIN_NET_PROFIT_LAMPORTS` would not have made those
routes executable. Discovery has to find a different route, size, or moment.

## Locked scope

- Discover atomic opportunities on the current Raydium / Meteora / Kamino set,
  including ranked long-tail pairs, LST pairs already present in inventory,
  and 3..=6 hop cycles.
- Orca integration is disabled pending written licensing permission. Phoenix and Kamino liquidation remain separate future work, each gated by source, license, and parity review.
- Universe ranking stays liquidity-first. Unsupported Token-2022 and thin
  unquotable pools stay rejected by the adapters.
- Close floor still requires repayment + modeled costs. The example lamport
  hurdle can fall to `1`. Live submit still requires a positive floor.
- Mainnet canary submit happens only after a passed simulation and the
  existing operator gates.
- Production reads stay JSON-RPC WebSocket. Yellowstone remains optional.
  ShredStream stays future.
- Sandwiching, front-running, wash trading, and fake pools are out of scope.

## Current system

| Path | Current behavior |
| --- | --- |
| Inventory | Meteora DLMM, DAMM v2, Raydium CLMM/CPMM, Kamino reserves |
| Universe | `select_route_universe` keeps every pool unless `SCAN_MAX_POOLS_PER_DEX` is set; then liquidity rank cuts |
| Candidates | Two-pool loops plus 3..=6 hop graph routes |
| Trigger | WebSocket updates dirty routes; exact-quote workers currently hydrate route snapshots over HTTP. This is a blocking architecture gap: production quote evaluation must move to the WebSocket account cache before live use. |
| Queue | Dirty routes were round-robin by index |
| Admission | `net_profit_raw >= min_net_profit` after modeled costs |
| Pump.fun | Registered. Quotes the documented bonding curve and builds `buyExactSolIn` / `sell`. |\n| Orca Whirlpools | Disabled. The current upstream license requires written consent for uses that could benefit competitors; do not enable the adapter until permission is documented. |
| Liquidations | No liquidation path in this workspace |
| Submit | Scanner never sends. Live bot submit stays gated |

## What creates a real opportunity

1. A trade or inventory change moves one pool and leaves another stale.
2. A longer cycle or LST pair has a net edge after fees.
3. A new supported venue quotes a different executable price for the same mint.
4. A Kamino obligation crosses its health limit and the liquidation bonus
   survives the collateral sale.

A lower profit hurdle only admits a route that is already net-positive after
costs. It does not repair a route that returns less than repayment.

## Parts

### Part 1 — discovery on the current venues (this change)

1. Prefer routes dirtied by a live WebSocket account update when spending the
   per-tick quote budget. Keep one fairness slot for older dirty routes when
   the budget is greater than 1.
2. Emit `discovery_funnel` from the final per-route statuses so near-misses
   (`positive_candidate_below_minimum_net_profit_floor`) are visible.
3. Set `.env.example` `MIN_NET_PROFIT_LAMPORTS=1`. Keep
   `MIN_NET_PROFIT_RAW=1`. Live submit still rejects a zero floor.
4. Keep ranked long-tail and LST pools in the unlimited default universe.
   Do not hardcode LST mints or pegs.

Exit: unit tests for event priority and fairness; scanner docs updated; no
signed transaction.

### Part 2 — new venues

1. Orca is disabled pending written licensing permission. Do not add
   `orca_whirlpools_core` or re-enable its adapter until the permission is
   documented, the source revision is pinned, and quote/instruction parity
   is proven against official fixtures.
2. Add Phoenix only after the order-book decode, lot size, and fill quote are
   pinned and fail-closed.
3. Pump.fun quotes the official `buyExactSolIn` / sell curve and builds the
   pinned IDL account lists.

Exit: adapter quote/instruction tests; scanner inventory classification; no
live submit.

### Part 3 — Kamino liquidations

1. Decode obligations, refresh health from oracle + interest, and reject
   unknown close-factor or bonus inputs.
2. Flash-borrow the debt mint, liquidate, swap seized collateral on a
   supported venue, repay in one v1 transaction.
3. Shadow/simulate first.

Exit: fixture tests for health, close factor, and atomic repay; no live
liquidation without a later canary gate.

### Part 4 — Mainnet canary execution

1. Read-only scan with Part 1 discovery.
2. Simulate any route whose net clears repayment + costs + the configured
   floor.
3. Submit one canary only if simulation passed and
   `APP_MODE=canary`, `ENABLE_LIVE_SUBMIT=true`, signer, and
   `I_UNDERSTAND_LIVE_TRADING=1` are all set.
4. Record finalized signature, CU, and wallet delta. A bundle id is not PnL.

Exit: measurement report. No submit if simulation fails.

**2026-12-20 run:** [`reports/MAINNET-DISCOVERY-EXECUTION-2026-12-20.md`](reports/MAINNET-DISCOVERY-EXECUTION-2026-12-20.md).
1,184 routes evaluated, 0 positive, no submit.

## Non-goals

- Widening slippage to force a fill.
- Treating a quote, simulation, or bundle id as realized profit.
- Adding ShredStream or a paid sender in this plan.
- Changing production infrastructure.

## Verification

- Part 1: `cargo test -p bot --bin scan_multi` for dirty-budget tests.
- Later parts: adapter fixtures, then `cargo test --workspace` and clippy
  before any canary.
- Mainnet canary: simulation log, then finalized transaction evidence.
