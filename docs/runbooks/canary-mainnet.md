# Canary and live mainnet gates

`Config::default` is fail-closed: `AppMode::Shadow`, `SignerBackend::Disabled`,
and `enable_live_submit=false` (`crates/arb-config/src/lib.rs`). A process that
loads only the default cannot sign or submit. Live submission requires all of:
`APP_MODE=production` or `APP_MODE=canary`, `ENABLE_LIVE_SUBMIT=true`, an
enabled signer backend, and `I_UNDERSTAND_LIVE_TRADING=1`.

`APP_MODE` and `ENABLE_LIVE_SUBMIT` override the default.
`CONFIG_PROFILE=shadow` forces shadow mode and `enable_live_submit=false`.
CI must not contain production keys. Do not treat a configured signer as
permission to submit.

## Preconditions (all modes)

- `cargo fmt --all -- --check`, `cargo test --workspace`, and
  `cargo clippy --workspace --all-targets -- -D warnings` pass on the release commit.
- ADR [0004](../adr/0004-multi-source-write-version-and-feed-merge.md) merge policy
  verified under dual-feed soak (gRPC + WS) in shadow.
- Kill switch file and `RiskLedger` limits configured in `config.json`.
- Submission journal and realized PnL ledger paths are durable and backed up.

## Shadow (explicit opt-out)

- `APP_MODE=shadow` or `CONFIG_PROFILE=shadow`.
- `CONFIG_PROFILE=shadow` also sets `enable_live_submit=false`.
- `ENABLE_LIVE_SUBMIT=false` keeps the production mode from sending.
- `SIGNER_BACKEND=disabled` on VPS templates (`docs/reports/HANDOFF.md`).
- Ingest: WebSocket required; optional gRPC with
  `cargo build -p bot --features geyser` when `GRPC_ENDPOINT` is set.

## Canary (limited live intent, still gated)

Canary means **prepared** transactions and full ops metrics, but submission stays
off until both config and operator checkbox allow it.

1. Run shadow soak ≥ documented minimum (`docs/runbooks/institutional-ops.md`).
2. Set `APP_MODE=canary` only after soak metrics are stable (reject rate, slot skew,
   reconciliation divergences, feed health).
3. Keep `enable_live_submit=false` during canary **dry** period; verify simulate +
   journal + exposure `record`/`release` pairing in logs.
4. Tighten `risk` JSON: low `max_trades_per_minute`, pool exposure caps, daily loss cap.
5. Human review: ADR 0004 dual-feed behavior, Kamino/Meteora validation paths,
   and pending reconciliation (`apps/bot/src/pending.rs`).

## Single-submit mainnet canary

One process may sign at most one transaction. The flags are process environment
and CLI arguments. Do not persist `ENABLE_LIVE_SUBMIT=true` or
`I_UNDERSTAND_LIVE_TRADING=1` into a committed config or `.env`.

```text
SOLANA_CLUSTER=mainnet-beta
APP_MODE=canary
ENABLE_LIVE_SUBMIT=true
MAX_TRADES_PER_MINUTE=1
I_UNDERSTAND_LIVE_TRADING=1
bot --max-live-submits 1 --max-runtime-secs 1200
```

`APP_MODE=canary` keeps the notional ceiling at `100_000_000` raw units, the
daily-loss ceiling at `0.1` SOL, and does not by itself enable Jito bundles.
The engine simulates the sealed transaction before any signature.
`SimulatedOnly` does not consume the budget. The first `Submitted` or
`BundleSubmitted` engages the kill switch, skips every later `run_once` in
that cycle and later cycles, polls landing status, then exits. If 1200 seconds
pass with no positive simulated opportunity, the process exits without signing.

The 2026-12-15 run did not sign. The full inventory did not stay subscribed on
the public WebSocket; the search that completed used eight pools per DEX.
See [the report](../reports/MAINNET-CANARY-2026-12-15.md).

## Live mainnet-beta (explicit human approval)

All must be true:

- Written operator approval recorded (change ticket / sign-off).
- `enable_live_submit=true` and signer backend enabled with KMS or HSM path
  (ADR-0005; no keys on disk in CI).
- `preflightCommitment=confirmed` aligned with blockhash source (default transport).
- Jito tip allowlist verified on cadence.
- Rollback: kill switch file, systemd stop, and journal replay procedure tested.

**Never** enable live submit in CI or via unreviewed config drift.

## Related docs

- [layering-execution-plan.md](../roadmap/layering-execution-plan.md)
- [0001-production-ops-layer.md](../adr/0001-production-ops-layer.md)
- [15-execution-best-practices.md](../15-execution-best-practices.md)