# Staged live validation runbook

Controlled path from read-only connectivity to authorized live execution.
Every stage has an entry condition, an exact command, and exit evidence. A
stage runs only after the previous stage's evidence exists. Shadow and
simulation remain the defaults; nothing here enables unrestricted trading.

Safety invariants that hold at every stage (enforced in code, see
`docs/roadmap/production-gates.md`):

- Kill switch, max daily loss, exposure caps, min net profit, signer policy,
  transaction integrity checks, duplicate-submission protection, stale-state
  rejection, and repayment protection are never removable by configuration.
- A manual kill-switch stop (`--kill-switch-engage`) latches until an
  explicit operator reset (`--kill-switch-reset`).
- Canary mode enforces the `CANARY_MAX_*` exposure ceilings independently of
  `CONFIG_PROFILE`; conflicting `CONFIG_PROFILE`/`APP_MODE` values are a hard
  startup error.
- Live submission requires ALL of: `APP_MODE=production` (or canary),
  `ENABLE_LIVE_SUBMIT=true`, an enabled signer backend, and
  `I_UNDERSTAND_LIVE_TRADING=1`.

## Stage 1 — Mainnet read-only connectivity

Entry: none. Loads no signing material, submits nothing.

```bash
RPC_HTTP_URL=https://api.mainnet-beta.solana.com \
SOLANA_CLUSTER=mainnet-beta \
cargo run -p bot -- --probe-rpc
```

Exit evidence: every configured endpoint answers `getEpochInfo` and reports
the observed cluster. A failing endpoint is removed or replaced before
continuing.

## Stage 2 — Real-time quotes and fee calculations (no signing)

Entry: Stage 1 evidence. Shadow mode (`APP_MODE=shadow`, the default) runs
the full quote path — account subscription, snapshots, adapter quotes,
optimizer, risk admission, transaction construction, simulation — and never
signs or submits (`SignerBackend::Disabled` stays the default).

```bash
APP_MODE=shadow ENABLE_LIVE_SUBMIT=false SIGNER_BACKEND=disabled \
RPC_HTTP_URL=<operator rpc> WS_URL=<operator ws> \
CONFIG_PATH=<operator config with loops> \
cargo run -p bot -- --max-cycles <N>
```

Exit evidence: cycle logs show quotes with fee/protocol-fee splits, non-zero
risk admissions or principled rejections, and zero signing activity.

## Stage 3 — Real transaction construction and simulation (no submission)

Entry: Stage 2 evidence. Shadow mode already builds and simulates the sealed
v1 envelope per cycle. Simulation happens before any submission path can be
constructed; with `ENABLE_LIVE_SUBMIT=false` the submitter is never built.

Exit evidence: simulation reports (`units_consumed`, logs, errors) recorded
in cycle logs for representative routes.

## Stage 4 — Signer validation (local, no funds movement)

Entry: Stage 3 evidence. The signing path is proven locally with an
ephemeral keypair by
`crates/arb-tx/src/lib.rs::v1_wire_roundtrips_deserializes_and_verifies_ed25519_signatures`
(sign, wire roundtrip, ed25519 verification, tamper rejection). In a real
deployment the operator additionally verifies that the configured
`WALLET_PUBKEY` matches the loaded keypair — enforced at bootstrap — and that
the wallet holds enough SOL for fees.

```bash
cargo test -p arb-tx v1_wire_roundtrips
```

## Stage 5 — Authorized, capped live transaction validation

Entry: ALL of the following, in the operator's explicit control:

1. Stages 1-4 evidence on the exact commit being deployed.
2. `APP_MODE=production` (or canary first), `ENABLE_LIVE_SUBMIT=true`,
   `I_UNDERSTAND_LIVE_TRADING=1`, enabled signer backend with a funded key.
3. Finite risk caps explicitly set: `MIN_NET_PROFIT_RAW > 0`,
   `MAX_NOTIONAL_RAW`, `MAX_DAILY_LOSS_LAMPORTS`, `MAX_TRADES_PER_MINUTE`,
   `MAX_PRIORITY_FEE_LAMPORTS`, `MAX_TIP_LAMPORTS`.
4. Canary first: `APP_MODE=canary` enforces the `CANARY_MAX_*` ceilings
   regardless of `CONFIG_PROFILE`.
5. Kill-switch file wired and reachable; operator knows
   `--kill-switch-engage` / `--kill-switch-reset`.
6. Reconciliation active (`RECONCILE_EVERY_N_CYCLES`) and the submission
   journal writable.

Stop conditions: any unexpected simulation result, any realized loss beyond
`MAX_DAILY_LOSS_LAMPORTS`, kill-switch engagement, or reconciliation
divergence. Profits move out only via the operator action
`bot --sweep-profits <LAMPORTS>` to the configured `PROFIT_WALLET_PUBKEY`
(refused while the kill switch is engaged, refused without an explicit
positive amount, refused when the profit wallet equals the hot wallet).

No stage of this runbook authorizes a bot-initiated live session by itself;
Stage 5 starts only on the operator's explicit command with the
acknowledgment variable set.
