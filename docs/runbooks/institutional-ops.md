# Institutional Operations Runbook

## 1. Pre-Flight Configuration Verification
Run redacted config inspection before starting any shadow/canary/live process:
```bash
CONFIG_DUMP=1 CONFIG_STRICT=1 cargo run --locked -p bot
```
Verify:
- `CONFIG_STRICT=1` exits with error if any unknown `HFT_*` / `JITO_*` / `ARB_*` env key is present.
- `app_mode`, `cluster`, and `origins` match intended environment.

## 2. Alert Response Procedures

| Alert / Metric | Condition | Immediate Action |
|---|---|---|
| `hft_reconcile_mismatches_total > 0` | Residual != 0 or finalized store divergence | Bot auto-engages `KillSwitch`. Inspect journal & ledger before resetting. |
| `hft_state_uncertain_total` climbing | Backpressure or WS drop | `FeedState` automatically triggers internal HTTP rebuild (`hft_backpressure_rebuilds_total`). If degraded > `MAX_DATA_LOSS_SECS`, bot halts. Check RPC/WS provider health. |
| `hft_deviation_last_lamports` drift | Persistent negative `actual_net - expected_net` | Check priority-fee percentile, slippage `MAX_SLIPPAGE_BPS`, and oracle freshness (`MAX_PRICE_AGE_MS`). |
| Jito `getTipAccounts` mismatch | Remote tip set != allowlist | Bot engages `KillSwitch` automatically. Verify Jito official tip accounts before updating `JITO_TIP_ACCOUNTS`. |

## 3. Manual Kill Switch Operations
- **Engage immediately** (running process polls every tick):
  ```bash
  cargo run --locked -p bot -- --kill-switch-engage "manual emergency stop"
  ```
- **Clear after post-mortem**:
  ```bash
  cargo run --locked -p bot -- --kill-switch-reset "verified residual=0 and rotated keys"
  ```

## 4. Rollout Gates
1. **Shadow soak (>= 14 days)**: `CONFIG_PROFILE=shadow`, `ENABLE_LIVE_SUBMIT=false`, verify zero unexpected state halts and stable P50/P99 latencies.
2. **Canary**: `CONFIG_PROFILE=canary`, strict `MAX_NOTIONAL_RAW`, `MAX_DAILY_LOSS_LAMPORTS`, `MAX_TRADES_PER_MINUTE`, verify `residual == 0` on every finalized trade.
3. **Production**: Requires written sign-off, external KMS/Env signer (no disk keypair), and branch-protected CI pass.
