# Sprint 1 — Execution Log

**Execution branch:** `fix/sprint-1-mainnet-shadow-full`  
**Audit/plan branch:** `sprint-1/mainnet-shadow-full-20261230`  
**Main base:** `2a9fbef0a004a6b3d325a01532ac97192a24cf73`  
**Code change commit included at branch creation:** `36d676d6210f4cebaab929352cafb36e476e3f50`

## Completed in this execution slice

### Finding S1-BUG-001 — curated market result depends on route iteration order
**File:** `apps/bot/src/scanner/scan_multi/curated.rs`

Before:
- `build_market_funnels` assigned `profitability = Some(classification)` for each route.
- The last classified route touching a market overwrote earlier results.
- Therefore the market-level `profitability_classification` and `final_state` could change when candidate ordering changed, even if the set of route evaluations was identical.

Change:
- Added an explicit, documented ordering over the existing profitability waterfall classifications.
- Aggregate classification now keeps the most advanced profitability stage observed, independent of iteration order.
- Added `exact_quote_route_count` and a sorted `profitability_classifications` count map to preserve the full market-level distribution rather than discarding all but one route result.
- Added a unit test that evaluates the same classification set in forward and reverse order and checks identical output, including precedence of `PROFITABLE_SHADOW`.

Safety:
- No quote math, sizing, provider, RPC, transaction, signer, or submit code changed.
- No Mainnet RPC call, simulation, signing, or transaction submission was performed.
- No profitability threshold was changed.

## Verification status
- GitHub source file read-back confirms the helper, aggregation, new report fields, and regression test are present on this branch.
- Workspace Rust CI is requested by the `fix/**` branch push trigger. Its result is pending until the GitHub Actions run is observed.
- No local cargo command was executed in this session; do not treat this change as test-passing until CI completes.

## Next audit targets
1. Reproduce the eight-market inventory funnel on Mainnet Shadow with the existing providers and read-only env.
2. Trace ANT/USDC and NVDAx/SOL through program-account discovery, adapter decode, hygiene, route graph, subscriptions, and quote queue.
3. Audit snapshot recovery and per-stage latency; preserve fail-closed freshness behavior.
4. Retrieve Devnet smoke failure logs and classify the cause.
5. Keep deployment blocked until VPS storage capacity is inspected and remediated safely.

## Approval boundary
No PR has been opened. No changes have been made to `main`. Mainnet Live and signing/submission remain disabled.
