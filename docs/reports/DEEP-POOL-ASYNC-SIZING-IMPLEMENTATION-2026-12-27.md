# Deep-pool selection, net-profit sizing, and async scanner hardening

Date: 2026-12-27

## Scope

This change hardens the read-only scanner and shared risk defaults. It does not enable signing or live submission and does not merge PR #138.

## Deep-pool selection

- The effective depth guard is the exact per-hop quote price impact, tightened to 50 bps (0.5%) by default in both `RiskConfig::default()` and `.env.example`.
- Every candidate size is evaluated against the impact guard before it can win the net-profit objective. Missing impact data fails closed. The final selected plan is checked again before simulation and by executor risk admission.
- Vault inventory ranking now uses the weaker side, `min(vault_x_raw, vault_y_raw)`, rather than summing incomparable token amounts. This is only a relative ordering signal within a mint pair; it is not a USD liquidity measure.
- No absolute USD TVL cutoff is fabricated from raw token balances. A trustworthy absolute USD threshold would require fresh mint decimals and price-oracle valuations for both sides.

## Loan sizing

The PR #138 parent already supplies the multiplicative global candidate grid, full-domain endpoints, bounded candidate budget, structural bin/tick boundaries, exact net-profit scoring, and guarded integer Golden Section refinement for stable curve segments. The objective includes swap/flash-loan/network/Jito costs. A global ternary search is deliberately not substituted because the exact DLMM/CLMM objective is discontinuous and not guaranteed unimodal. The selected size is an exact-quote winner, not the largest possible principal.

## Async and bounded work

- Mainnet and Devnet venue program-account scans run concurrently on scoped worker threads. The RPC implementation is blocking, so scoped workers isolate that blocking I/O from the scanner event loop.
- The existing persistent quote worker pool remains responsible for concurrent route evaluation and revision-tagged stale-result rejection.
- Both job and result channels are bounded at two queued items per worker; slow result consumption back-pressures quote workers instead of accumulating an unbounded result backlog.
- Venue failures fail the inventory bootstrap; no partial venue universe is silently published.

## Validation status

GitHub Actions must validate this branch. No local Cargo execution was available through the connected GitHub-only workflow in this turn. Required checks include formatting, bot tests, config tests, optimizer tests, Clippy, and scanner integration tests. Mainnet shadow scans are still required to measure the effect of the 0.5% impact cap against real pool depth and route throughput.

## Safety

No transaction was signed or submitted. The PR must remain unmerged until CI and read-only Mainnet/Devnet evidence are reviewed.
