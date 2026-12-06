# MAINNET_READINESS

## Actual state: NOT READY for unapproved live trading (by design)
The system ships **fail-closed**: `APP_MODE=read-only`, `ENABLE_LIVE_SUBMIT=false`,
`SIGNER_BACKEND=disabled` by default. Live submission requires explicit operator
overrides and passes `validate_config` (`arb-config/src/validate.rs:46-92`).

## Verified capabilities (source + build)
- Protocol math correct (CPMM, CLMM, DLMM, DAMM v2, Kamino) — integer/checked only.
- Transaction v1/4096 composition, size/account caps, fee reconciliation — tested.
- Centralized ENV config with startup validation and live-mode safety bounds.
- Dynamic (non-fixed) trade sizing via bounded optimizer.
- Double-entry zero-sum profit/repayment accounting.
- State integrity: fork guard, dedup, slot-skew coherence, finalized reconciliation.
- Fail-closed gates: kill switch, risk gate, signer policy allowlist.

## Missing / open before any live canary
1. **Live mainnet pool discovery** is not wired (static inventory file, D1).
2. **v1 mainnet feature activation** (SIMD-0385) must be confirmed on the target
   cluster; otherwise `seal_auto` uses V0+ALT.
3. **Devnet/Mainnet differential runs** for the residual TRADEOFF items
   (backpressure D2, staleness D3, confirmed-vs-finalized D4).
4. **Jito tip-account refresh** and tip floor verification against live
   `getTipAccounts`.
5. **Oracle** for non-WSOL loan mints must be configured (`LOAN_MINT_RAW_PER_LAMPORT`
   or a live `PriceOracle`), else non-WSOL loops are rejected (correct).

## Required canary procedure (strictly bounded)
- Explicitly authorized hot wallet, dedicated small balance.
- `APP_MODE=canary` with `ENABLE_LIVE_SUBMIT=true`, `SIGNER_BACKEND=env`.
- Strict per-tx loss cap, daily loss cap, `MIN_NET_PROFIT_RAW > 0`, explicit
  `MAX_NOTIONAL_RAW`, `MAX_PRIORITY_FEE_LAMPORTS`, `MAX_TIP_LAMPORTS`.
- Emergency stop (`KILL_SWITCH_FILE`) able to halt new submissions instantly.
- Post-execution reconciliation (signature + balance delta) required before any
  size increase; never auto-scale beyond configured risk budget.

## Risk controls present
Kill switch, risk ledger (daily loss + trade rate), pool exposure ledger,
signer policy (program allowlist, per-tx value cap, tip cap), simulation-first
execution, no live submit in shadow/read-only.