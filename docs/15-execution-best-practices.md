# Execution best practices: research findings and code status

Research date: **2026-12-01**. This document records what the primary sources say
about landing arbitrage transactions on Solana, and maps every finding to the
current code: **implemented**, **partially implemented**, or **gap**.

It is a working document for the production gates, not a claim of production
readiness. Live submission stays disabled by default.

## Sources

| Source | What it covers |
| --- | --- |
| [Jito — Low Latency Transaction Send](https://docs.jito.wtf/lowlatencytxnsend/) | bundles, tipping, tip accounts, rate limits, `jitodontfront`, uncled blocks |
| [Jito tip floor API](https://bundles.jito.wtf/api/v1/bundles/tip_floor) | live landed-tip percentiles (queried 2026-12-01) |
| [Meteora DLMM SDK](https://github.com/MeteoraAg/dlmm-sdk) | bin traversal, quote parity harness |
| [Raydium SDK v2](https://github.com/raydium-io/raydium-sdk-V2) | CLMM/CPMM pool and swap API surface |
| [Kamino KLend](https://github.com/Kamino-Finance/klend) | flash borrow/repay program ids and account model |
| Solana fee model (docs unavailable at fetch time, 429) | per-CU priority fee, compute budget |

## Findings

### 1. Priority fee depends on transaction version

On legacy and v0, the network charges
`micro_lamports_per_cu * compute_unit_limit / 1_000_000` lamports, and
`ComputeBudgetProgram` instructions set the CU limit and CU price.
`getRecentPrioritizationFees` still returns micro-lamports per CU.

On Transaction v1 (SIMD-0385, mainnet 2026-09-15 epoch 1035) the priority fee
is a **total in lamports** in the message config. ComputeBudget instructions
are no-ops for v1 resource accounting. Unset v1 CU and loaded-accounts limits
budget **zero**. This repository is v1-only: it converts the sampled
micro-lamports-per-CU price into that total with
`ceil(micro_lamports_per_cu * compute_unit_limit / 1_000_000)` and writes the
total into `TransactionConfig.priorityFee`. Forwarding the RPC sample as a
lamport total would under-price by roughly the CU limit.

**Status: implemented.** `arb-executor::priority_fee` takes a configurable
percentile of the account-scoped samples and converts it to a v1 total lamport
value with `ceil`, capped by `risk.max_priority_fee_lamports`. The cache is
keyed by the writable account set, so a hot pool pair cannot reuse another
pair's fee distribution.

### 2. Fee samples are account-scoped

`getRecentPrioritizationFees` accepts a writable-account list and returns fees
paid by transactions that wrote those accounts. Sampling without accounts
averages unrelated markets.

**Status: implemented** (account list forwarded, cache keyed by the same list).

### 3. Bundle landing is decided by the tip, not the priority fee

> "When using `sendBundle`, only the Jito tip matters."

Priority fee still influences banking-stage inclusion, but inside the bundle
auction the bid is the tip. Paying a large priority fee *and* a large tip on the
same bundle double-pays for the same block space.

**Status: partially implemented.** The tip is a profit-share
(`tip_profit_bps` of gross profit, floored at the 1,000 lamport protocol
minimum, capped by `risk.max_tip_lamports`). The priority fee is not reduced
when bundle dispatch is enabled. Operational guidance: with
`jito.bundle_enabled = true`, set `risk.max_priority_fee_lamports` to an
anti-spam floor and let the tip carry the bid.

**Gap:** no automatic 70/30 priority-fee/tip split for the `sendTransaction`
path, and no tip-floor-driven sizing (see §4).

### 4. Tips should track the live tip floor

The live tip floor on 2026-12-01 was:

| Percentile | SOL | lamports |
| --- | --- | --- |
| 25th | 1.00e-6 | ~1,000 |
| 50th | 1.73e-6 | ~1,729 |
| 75th | 1.02e-5 | ~10,170 |
| 95th | 1.79e-4 | ~178,603 |
| 99th | 2.67e-4 | ~266,658 |

A profit-share tip can fall below the market floor on small opportunities and
above it on large ones. The production shape is
`tip = clamp(market_floor(percentile), 1_000, min(max_tip, profit_share))`.

**Gap:** the tip floor is not polled. Sizing is profit-only today.

### 5. Tip accounts must be chosen at random and excluded from ALTs

Jito recommends picking one of the eight tip accounts at random to reduce
contention, and warns that tip accounts must **not** be resolved through an
address lookup table (tips do not prioritise non-Jito leaders, and ALT-resolved
tips are wasted).

**Status: implemented.** The engine picks the tip account with a SplitMix64 mix
of the cycle slot and the current time, so concurrent searchers do not
converge on one account. Transaction v1 cannot use address lookup tables at
all, so the ALT caveat is structurally satisfied.

### 6. Block-engine rate limit is 1 request/second/IP/region

`getBundleStatuses`, `getInflightBundleStatuses` and `sendBundle` share the
default limit; exceeding it returns 429. Status polling must be throttled, and
up to five ids can be batched per call.

**Status: implemented (throttle), gap (batching).** `poll_pending` now polls at
most once per second and issues at most four status calls per tick, so a burst
of submissions cannot exceed the limit. Each submission is still queried
individually; batching five bundle ids per call is a follow-up optimisation.

### 7. `sendBundle` is atomic, but uncled blocks can unbundle it

Bundles execute all-or-nothing within one slot. However, if the block is
uncled, third parties may rebroadcast individual transactions, which then hit
the normal banking stage without bundle atomicity or revert protection.

**Status: partially implemented.** The route is a single atomic transaction
(flash borrow → swap → swap → repay → tip), so a rebroadcast transaction either
reverts entirely or settles inside its slippage guards
(`min_amount_out` computed from the risk floor). There is no explicit
pre/post balance assertion instruction, and no `jitodontfront` account.

**Gap:** add `jitodontfront` as a read-only account when the DEX leg can carry
one safely, and consider an explicit post-balance assertion.

### 8. `jitodontfront` prevents bundle front-running

Any bundle containing a transaction with a `jitodontfront…` account is rejected
unless that transaction is first in the bundle. This is the supported way to
stop another searcher from sandwiching the arb legs.

**Gap:** not implemented. Adding the account requires a protocol-level
remaining-accounts slot, so it must be added per adapter with quote parity
tests, not as a blind extra meta.

### 9. Minimum bundle tip is 1,000 lamports

Below the minimum a bundle is not considered at all.

**Status: implemented.** `MIN_BUNDLE_TIP_LAMPORTS` floors the dynamic tip, and
a configured `max_tip_lamports` below the minimum disables the tip instead of
submitting an unlandable bundle.

### 10. Landing probability must be measured per bid level

Landing is a function of the bid, so a single global success rate
mis-ranks opportunities. The tracker must be fee-bucketed and only trusted
after enough samples.

**Status: implemented.** `arb-executor::landing` keeps a fee-bucketed EWMA
(bucket width 10,000 lamports) plus a global fallback, exposes a probability
only after `landing_min_samples`, and bounds the bucket map at
`MAX_FEE_BUCKETS` (256) by evicting the least-observed bucket. The static
`LandingFactors` remains a cold-start prior only.

### 11. Simulate the final transaction, then submit

Quote-time simulation does not prove the composed transaction lands: compute
budget, account ordering, signer privilege and the v1 size limit all fail at
build time, not quote time.

**Status: implemented.** The engine seals the v1 message, enforces the
4,096-byte and 64-inline-address limits, simulates the sealed transaction and
only then dispatches. A simulation failure is a typed rejection counted in
metrics.

### 12. Every cost input must be explicit

An unknown fee, missing state or unpriceable profit must reject, never default
to zero.

**Status: implemented.** `RiskRejection::UnknownFeeInput` covers missing
lamport valuation and over-cap tips; `docs/07-risk-rejection-policy.md` is the
authoritative list.

## Action list

| Priority | Action | Owner surface |
| --- | --- | --- |
| P1 | Poll `bundles.jito.wtf/api/v1/bundles/tip_floor` and clamp tips to the market floor | `apps/bot` source + `arb-executor::priority_fee`-style module |
| P1 | Reduce priority fee automatically when `jito.bundle_enabled` is true | `arb-executor::engine` |
| P2 | Batch up to 5 bundle ids per `getBundleStatuses` call | `arb-executor::landing` trait + `apps/bot` |
| P2 | Add `jitodontfront` read-only account per adapter, with quote parity tests | protocol adapters |
| P3 | Post-swap balance assertion instruction for uncled-block safety | `arb-tx` composition |
| P3 | 70/30 priority-fee/tip split for the direct `sendTransaction` path | `arb-executor::engine` |

## What this does not change

- No live submission is enabled by this document.
- Shadow soak, provider fault-injection, independent review and explicit human
  approval remain open production gates
  (`docs/roadmap/production-gates.md`).
- Protocol crates stay transport-free; all polling lives in `apps/bot`.
