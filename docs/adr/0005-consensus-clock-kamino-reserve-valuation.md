# ADR 0005: Consensus-clock Kamino reserve valuation

- Status: Accepted for this implementation
- Date: 2026-12-16
- Scope: PriceOracle contract, executor route evaluation, bot Kamino oracle

## Context

Kamino market_price_last_updated_ts is written using Solana's Clock sysvar and
has second precision. The previous executor oracle compared it with VPS wall
clock time, while the scanner compared it with the Clock captured alongside
the account snapshot. That made the scanner and executor disagree when the host
clock drifted. The oracle also selected the first reserve ordered by public key,
rather than the reserve actually used for the loan.

## Decision

PriceOracle receives the route's exact flash-loan reserve and the consensus
Unix timestamp associated with the route evaluation. The Kamino oracle values
the loan mint from that exact reserve, then selects the freshest positive WSOL
reserve price among monitored candidates. Reserve snapshots newer than the
route slot are rejected. A missing/stale candidate remains a hard rejection;
age limits are not widened and prices are not silently replaced with a host
clock or unrelated spot source.

The bot keeps all WSOL price-reserve candidates in its WebSocket working set.
Other mint reserves are not all subscribed solely for valuation because the
route's actual flash reserve is already a required account.

## Consequences

- Scanner and executor compare Kamino timestamps against the same Solana Clock
  domain.
- Reserve selection is route-specific for the borrowed mint and freshness-
  ordered for the WSOL price anchor.
- The PriceOracle interface now requires the reserve identity and cluster
  timestamp, so downstream implementations and tests must supply both.
- Missing/stale oracle state still prevents execution (fail closed).
