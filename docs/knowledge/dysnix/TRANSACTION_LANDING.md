# Transaction landing

**Tags:** `Tx Landing`, `Jito`, `Solana HFT`

Landing means the cluster **committed** the transaction. A bundle id, an HTTP 200, or a `received` status does not.

## This repository

- Dispatcher submits to Jito, journals the signature first, then polls bundle status and signature status.
- Landing probability is a fee-bucketed EWMA from those observations. Until enough samples exist, `landing_prior_bps` (default 2,500) only affects **sizing order**. The risk gate still admits or rejects (`README.md`, ADR 0001).
- Realized PnL uses finalized `getTransaction` (v1) and token/SOL deltas (`docs/19-finalized-transaction-reconciliation.md`).
- The primary HTTP URL used for blockhash, simulation, and submit is not silently swapped with the account-read failover URL (`docs/03-live-data-and-websocket.md`).

That design already refuses the failure mode Dysnix describes: counting a relay ACK as profit.

## Vendor targets (do not adopt as SLOs)

HFT article targets: 99%+ landing, 80%+ first-block with SWQoS, confirmation under 2 seconds, drop rate under 1%, p50 under 10 ms, p95 under 50 ms, p99 under 100 ms, slot lag 0–1, 99.99% uptime. Class: **marketing**. This repo has no measurement that those hold for its transactions.

Beam comparison (20 runs, their wallets): average time-to-land 330 ms on Beam vs 457 ms on “standard RPC”, P90 589 vs 1,065, **every** transaction landed on both paths. If every transaction landed, the test did not measure inclusion under loss. It measured delay in a sample where inclusion was 100%. The author of the MEV article says the sample is small. Class: **unverified**, easy to over-read.

“83% first-block hit rate thanks to SWQoS” in the HFT article has no table. Class: **unverified**.

## Levers that are real

| Lever | Effect | In this repo |
| --- | --- | --- |
| Recent blockhash | Expires. The HFT article says roughly 150 slots, about a minute. Not re-checked via Solana MCP | Existing submit path must refresh blockhash. Do not invent a new expiry constant from the article |
| Compute limit | Priority fee is on the **requested** limit | Size from simulation. Already the project rule |
| Priority fee | Order among packets the leader has | Dynamic, capped. Keep |
| Jito tip | Bundle auction | Minimum 1,000 lamports enforced. Do not hardcode a “market” tip from a blog |
| SWQoS / staked peer | Share of leader TPU capacity during congestion | Not implemented in-process. A provider either offers it or not. Future-only, and not required to run shadow mode |
| Parallel send | More chances a leader sees the bytes; more duplicate risk and more rate-limit spend | Not approved. One signed transaction can be sent twice; the leader should execute it once, but two bundles with different tips are two auctions. Design that before coding |
| `simulateTransaction` | Drops obvious failures before a tip | Required by project docs before live submit. A simulation is not a landing promise (`README.md`) |

## Beam

RPC Fast describes Beam as a sender that uses SWQoS partners and the Jito block engine, with modes `fastest` and `mev_protect`. Tips are **not** inserted by Beam; the application adds them. Free accounts get **1 tx/s**. `sendBundle` on Beam is listed on paid bundles (Stream and above on the pricing page). The streaming page prices an extra 10 tx/s near **$50** and the pricing page near **$45**, with a quarterly bill. See price conflicts in [RPC_FAST_PRODUCT_ANALYSIS.md](RPC_FAST_PRODUCT_ANALYSIS.md).

Beam is a paid (above 1 tx/s) commercial relay. It is **not** an approved submit path. The Jito dispatcher stays the execution integration. S20, S21, and S27 repeat a 50 ms vs 457 ms landing pair and Start-plan caps of 60 sends per minute. S21’s own table is 12 of 20 same-slot landings, which fails the n≥1,000 rule on that same page. Do not treat either figure as measured here. See [articles/solana-transaction-landing-rate.md](articles/solana-transaction-landing-rate.md).

## Congestion fallback

The HFT article’s checklist — 3 to 5 endpoints, fan-out, stop retrying after one confirmation, do not re-sign until the blockhash expires — is ordinary reliability engineering. Implementing fan-out without idempotency and without a single journaled signature would break the reconciliation ledger. Any future fan-out has to keep one signature and one journal row. Not in scope for this knowledge pass.
