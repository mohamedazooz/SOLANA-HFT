# Multi-DEX Opportunity Scanner

## Scope

apps/bot/examples/scan_multi.rs builds two-pool loops across:
- Meteora DLMM
- Raydium CLMM (static-fee pools; dynamic-fee CLMM is explicitly rejected)
- Raydium CPMM

It groups pools by unordered mint pair, filters Kamino kLend reserves against live on-chain reserve state, and creates both directions for each supported loan mint. The scanner is read-only: it never signs, simulates, or submits a transaction.

## Discovery and on-chain validation

The PowerShell bootstrap uses the official protocol data APIs: Meteora DLMM pool list, Raydium v3 pool list (poolType=all), and Kamino market/reserve metrics. These APIs are an inventory index, not proof that an account is a valid pool or reserve. Candidate accounts are fetched from RPC and decoded by protocol adapters. Adapters validate program ownership, account layout, pool mints, token-program ownership, vault mint relationships, pool state, and required quote dependencies. Kamino reserves are decoded from chain state and filtered for active status, emergency mode, disabled flash loans, and available liquidity.

Raydium classification is based on programId matching the configured CLMM or CPMM program ID, not on the API's generic poolType=all label. Dynamic-fee CLMM pools remain unsupported and are skipped rather than approximated.

Pagination and network retries are bounded. If Meteora's advertised page count exceeds MaxPages, or Raydium still reports another page at the cap, the bootstrap reports a truncated inventory.

## WebSocket-driven route refresh

The initial exact quote discovers the full account closure for each selected route: pool accounts, vaults, mints, bin arrays, bitmap extensions, tick arrays, observations/oracles, reserve dependencies, and Clock. The scanner subscribes to this dependency set (up to 400 accounts).

WebSocket notifications are change triggers, not a coherent multi-account snapshot. Immediately after subscription setup, the scanner reconciles every selected route once to close the quote-to-subscribe race. Subsequent updates mark only affected routes dirty; the scanner then fetches a fresh, single-context getMultipleAccounts snapshot and re-runs the exact quote and size optimizer. If selected DLMM bins or CLMM tick arrays move, newly discovered dependencies are subscribed. Old subscriptions are retained for the lifetime of this one-shot scan to avoid gaps.

After a WebSocket reconnect, the scanner marks every selected route dirty because PubSub does not replay missed account history. It refreshes those routes from HTTP snapshots before reporting them again. ws_monitor_coverage_complete=false means the subscription cap prevented complete dependency coverage for that route.

## Coherent quote snapshot and optimizer

For each route evaluation, the scanner:
1. Fetches pool, reserve, mint, and Clock bootstrap accounts.
2. Asks protocol adapters for required and optional quote accounts.
3. Loads optional bitmap extensions and re-discovers the account closure.
4. Fetches the final route account set in one confirmed getMultipleAccounts response.
5. Rejects routes needing more than 100 accounts rather than combining separate RPC contexts.
6. Requires max_slot_skew=0 and uses the bounded exact-in optimizer against reserve available liquidity.

The HTTP response context slot is the quote slot for all accounts in that response. minContextSlot alone is not proof that multiple independent calls represent one bank snapshot. A coherent quote snapshot does not guarantee a transaction will land in the same slot.

## Profit and execution-cost semantics

DEX and Token-2022 fees already reflected in quote output are not subtracted twice. Kamino repayment/fee and configured lamport costs are applied by the strategy cost ledger.

The scanner defaults SCAN_BASE_FEE_LAMPORTS to 5,000 as a one-signature estimate. To expose a fully costed candidate, explicitly configure all three values:
- SCAN_BASE_FEE_LAMPORTS
- SCAN_PRIORITY_FEE_LAMPORTS
- SCAN_JITO_TIP_LAMPORTS

Explicit zero is allowed when that cost is intentionally zero. Costs must also be convertible into the loan-mint denomination. If any input or conversion is missing, net_profit_raw is null; profit_after_modeled_costs_raw is only an estimate and status is positive_estimate_costs_incomplete. A fully costed positive candidate is labelled positive_candidate_requires_simulation, never a confirmed executable opportunity. Simulation, transaction message fee calculation, and Jito auction/landing validation remain execution gates.

## Run

From the repository root:

    .\apps\bot\scripts\scan_multi.ps1

Or run the Rust example with a previously generated inventory file:

    cargo run -p bot --example scan_multi

The script's default WebSocket watch is 3 seconds; the Rust example defaults to 5 seconds when SCAN_WATCH_SECONDS is unset. The JSON report is written to the OS temp directory as solana-hft-multi-dex-scan.json. It contains no RPC or WebSocket URLs.

Optional controls:
- MeteoraPageSize (default 1,000)
- RaydiumPageSize (default 200)
- MaxPages (default 200)
- WatchSeconds (script default 3; 1?60)
- MaxExactRoutes (script default 8; Rust default 24, max 100)
- SCAN_BASE_FEE_LAMPORTS, SCAN_PRIORITY_FEE_LAMPORTS, SCAN_JITO_TIP_LAMPORTS (all must be explicitly set for net_profit_raw to be populated)

## Safety and current limitations

- Discovery, quote evaluation, and WebSocket monitoring are read-only.
- The first 512 candidate routes are retained; at most 200 are included in the route summary.
- Exact quotes are attempted for at most 100 routes per run.
- The WebSocket dependency subscription cap is 400 accounts; per-route coverage is reported.
- Routes whose full quote-account set exceeds the single-call 100-account limit are rejected rather than quoted from mixed snapshots.
- Dynamic-fee Raydium CLMM pools are excluded until their exact fee path is implemented and differentially tested.
- This is a one-shot scanner with a bounded watch window, not a persistent service. A positive result is not executable until transaction simulation and risk gates pass.
