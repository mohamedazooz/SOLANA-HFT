# Mainnet opportunity I/O trace — 2026-12-20

This traces the scanner quote path after the discovery measurement in
[`MAINNET-DISCOVERY-EXECUTION-2026-12-20.md`](MAINNET-DISCOVERY-EXECUTION-2026-12-20.md).
No transaction was signed or submitted.

## Path

1. `scan_multi::run`
   - In: inventory pools/reserves, RPC URLs, env floors.
   - Out: candidate routes, exact evaluations, `discovery_funnel`.
2. `evaluate_candidate`
   - In: RPC URLs, one closed candidate, DEX router, Kamino adapter.
   - Out: JSON evaluation or `quote_rejected` with a reason.
3. `evaluate_candidate_inner`
   - In: candidate hops, bootstrap keys.
   - Out: coherent `SnapshotView`, decoded reserve, sized plan.
4. `fetch_snapshot_view`
   - In: URL list, account keys.
   - Out: one same-slot view, or `coherent same-slot route snapshot failed`.
5. Adapter `quote_exact_in` / hop walk
   - In: pool, snapshot, amount, direction.
   - Out: `amount_out`, fees, consumed input.
6. `external_costs`
   - In: snapshot, loan mint, route pools, WSOL reserve.
   - Out: base/priority/tip lamports and loan-mint conversion.
7. `converge_multi_hop_tip_with_sizing_scored`
   - In: route, sizing bounds, modeled costs.
   - Out: best exact plan by net after costs.
8. Admission
   - Gross = final output − repayment.
   - Net = gross − converted network/priority/tip costs.
   - Positive net still requires simulation.

## Least-bad and gross-positive routes from the first measurement

Best net: USDC loan, gross `-3`, repayment `31`, net `-302`. The cycle
already returned less than repayment.

Four routes had positive gross and negative net:

| Loan | Hops | Loan raw | Gross | Net | Why net lost |
| --- | ---: | ---: | ---: | ---: | --- |
| WSOL | 3 | 104,785 | +13 | -17,587 | base 5,000 + priority 12,600 lamports |
| jitoSOL | 4 | ~122,697 | +113 to +155 | about -3,642 | 5,000 lamports converted by WSOL bridge |

A 13-lamport WSOL edge cannot pay the 5,000-lamport signature fee. That is
not a quote bug.

## Defects found

1. 524 routes failed because every configured RPC returned
   `error sending request` on three attempts. Those routes were never quoted.
2. Non-WSOL valuation only bridged through the first and last hop. A
   multi-hop route whose WSOL pair sits in the middle could fail closed.
3. Snapshot error redaction required an exact URL match. One rewritten
   fallback URL kept its query string in the temp scan report. The report
   was redacted after discovery. Rotate that provider key.
4. `SCAN_WS_MAX_ACCOUNTS` default 320 skipped 9,715 watch keys. Exact HTTP
   quotes still ran for the 1,184 scheduled routes.

## Fixes in this pass

- Retry one coherent-snapshot transport failure after 250 ms.
- Value non-WSOL loans from any hop pool that trades the loan mint against
  WSOL.
- Redact every URL in snapshot errors and in the written scan report.
- Count gross-positive routes in the scanner summary.

A later measurement records whether those fixes produce a positive net.
