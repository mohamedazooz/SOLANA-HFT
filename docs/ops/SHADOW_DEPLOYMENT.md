# P3 Shadow Deployment Runbook (docs only — no deployment performed)

Status: **preparation only**. This runbook does not provision hosts, does not
enable live submission, and contains no credentials or invented endpoints.
Every step that spends money, holds keys, or can submit a transaction is
marked **APPROVAL-GATED** and requires separate, explicit human approval
before it is executed. Nothing here authorizes trading.

Scope note on sources: env-var names below were read from the code in this
checkout (cited as `file:line`). Where the code has no such env var, this
runbook says so plainly instead of inventing one.

---

## 1. Bare-metal sizing (starting point, not a measured requirement)

- **APPROVAL-GATED — host provisioning.** Renting/buying any host requires
  human approval and a budget decision. No host is provisioned by this doc.
- Recommended starting class for shadow evaluation: AMD EPYC bare metal
  (high single-thread boost matters more than core count for the hot
  quote/eval path), NVMe local storage (WAL appends + audit logs are
  fsynced; see `apps/bot/src/realized_pnl_ledger.rs:244-260` append/flush),
  wired NIC, NTP-disciplined clock (slot/time coherence checks reject stale
  snapshots; clock skew directly causes rejects).
- RAM/CPU figures are deliberately **not** asserted as requirements: the
  repo contains no benchmark establishing them. Validate by running shadow
  on the candidate host class and measuring quote-queue depth, snapshot
  failures, and CPU before committing to a fleet size. Treat any specific
  core/RAM number in planning chats as a hypothesis, not a finding.
- Build on the target host class only if using the documented server-only
  override in `.cargo/config.toml` (`RUSTFLAGS="-C target-cpu=native"` is a
  per-invocation shell setting there — never committed). The default image
  (`Dockerfile`) builds a portable binary.

## 2. Region rationale: Frankfurt/Amsterdam primary, NY/Chicago secondary

- Solana validator stake and RPC/block-engine infrastructure are
  concentrated in North America and Europe; the bot's latency budget is
  dominated by (a) account-update arrival time over WebSocket and
  (b) submission round-trip to the block engine / RPC. Co-locating in
  Frankfurt or Amsterdam (primary) puts the process one short hop from a
  large share of EU validators and Jito block-engine presence in-region;
  NY/Chicago (secondary) covers the largest US validator/market cluster
  and provides a failover region with independent network paths.
- This is a **latency rationale, not a guarantee**: validate empirically in
  shadow by comparing WS notification staleness and (APPROVAL-GATED, later)
  landing latency per region. Do not multi-home a single bot process across
  regions — account state must stay slot-coherent in one process.
- **APPROVAL-GATED — region/host purchase and any paid RPC/Jito contracts.**

## 3. Feed setup (as actually used in code)

Production account ingestion in this repo is JSON-RPC WebSocket. Env names
actually read by the bot/config (cite — do not rename):

| Purpose | Env var(s) | Source |
|---|---|---|
| WS primary | `WS_URL` | `crates/arb-config/src/env.rs:44`, `apps/bot/src/bin/ws_probe.rs:88` |
| WS fallbacks | `WS_FALLBACK_URLS`, `SOLANA_WS_PRIMARY`, `SOLANA_WS_FALLBACK_1..8` | `crates/arb-config/src/env.rs:45-58` |
| HTTP RPC primary | `RPC_HTTP_URL` | `crates/arb-config/src/env.rs:18` |
| HTTP RPC fallbacks | `RPC_HTTP_FALLBACK_URLS`, `SOLANA_RPC_PRIMARY`, `SOLANA_RPC_URL`, `SOLANA_RPC_FALLBACK_URLS`, `SOLANA_RPC_FALLBACK_1..8` | `crates/arb-config/src/env.rs:19,30-40` |
| Cluster | `SOLANA_CLUSTER` | `crates/arb-config/src/env.rs:13`; default `mainnet-beta` in scanner run path (`apps/bot/src/scanner/scan_multi/run.rs:1342`) |
| Realized-PnL ledger path | `HFT_REALIZED_PNL_LEDGER` (default `data/realized-pnl-ledger.json`) | `apps/bot/src/bootstrap.rs:727-728` |
| Submission journal path | `HFT_SUBMISSION_JOURNAL` | `apps/bot/src/bootstrap.rs:502` |

Yellowstone gRPC / ShredStream — **not wired as env-configured feeds in this
checkout; do not invent env names for them**:

- A repo-wide search found **no** `YELLOWSTONE_*`, `SHREDSTREAM_*`, or
  ShredStream env-var reads in `apps/bot`. Yellowstone appears only as a
  provider label in normalization code (`crates/arb-ingestion/src/yellowstone.rs:52,183`
  and `crates/arb-state/src/lib.rs:45`).
- Older docs in this repo reference `apps/bot/src/yellowstone_grpc.rs` and a
  `GRPC_ENDPOINT` variable (e.g. `docs/knowledge/README.md:36`,
  `docs/architecture/ONCHAIN_OFFCHAIN_BOUNDARIES.md:69`), but that file does
  **not exist in this checkout** (verified: `apps/bot/src/*.rs` listing has
  24 files, none of them `yellowstone_grpc.rs`/`geyser_impl.rs`). Treat those
  doc references as stale until the worker lands.
- Repo policy (unchanged by this runbook): production ingestion stays
  JSON-RPC WebSocket; Yellowstone gRPC, ShredStream, TxStream and paid
  senders are future options, not approved dependencies
  (`AGENTS.md` rule 14; `docs/knowledge/dysnix/README.md`).
- ShredStream specifically: in-repo research notes a Jito sunset notice
  (2026-09-05) with DoubleZero migration recommended
  (`docs/research/SOLANA-ARBITRAGE-AUDIT-2026-12-22.md:12`). Do not build a
  deployment plan that depends on ShredStream without re-verifying its
  status. **APPROVAL-GATED** if ever pursued (paid endpoint + new dep).

Shadow feed checklist: set `WS_URL` + fallbacks and `RPC_HTTP_URL` +
fallbacks from your provider (**APPROVAL-GATED** if paid), keep
`ENABLE_LIVE_SUBMIT=false` (see §6), confirm the process logs a
slot-coherent working set (`apps/bot/src/bootstrap.rs:719-726`).

## 4. Jito / SWQoS notes

- Bundle path is **off by default**: `JITO_BUNDLE_ENABLED` defaults false
  (`apps/bot/src/scanner/scan_multi/pricing.rs:958`); a non-zero fixed tip
  while bundles are disabled is a config error (`pricing.rs:886`).
- Tip policy envs actually read: `JITO_TIP_PROFIT_BPS`
  (`pricing.rs:959`, validated 0..=10000 at `pricing.rs:881`),
  `SCAN_JITO_TIP_LAMPORTS` (`pricing.rs:962`), and
  `SCAN_JITO_TIP_ACCOUNT` for simulation (`simulation.rs:378`).
  Config-level Jito envs: `JITO_BLOCK_ENGINE_URL`,
  `JITO_BLOCK_ENGINE_FALLBACK_URLS`, `JITO_TIP_ACCOUNTS`,
  `JITO_TIP_ACCOUNTS_REFRESH_SECS`, `JITO_DONT_FRONT_ACCOUNT`
  (`crates/arb-config/src/env.rs:78-88`). Tip-floor polling uses the Jito
  tip-floor URL constant in `apps/bot/src/rpc.rs:720-721`.
- Shadow implication: with bundles disabled and live submit off, Jito
  interaction in shadow is at most read-only diagnostics (tip accounts /
  tip floor). Enabling `JITO_BUNDLE_ENABLED=true` is part of the live rung
  and is **APPROVAL-GATED**.
- SWQoS / paid senders: no SWQoS env var or sender client was found in
  `apps/bot` during this audit. Do not document one as available. Any SWQoS
  integration is future work requiring its own approval (**APPROVAL-GATED**).

## 5. Shadow-mode verification checklist

Shadow invariants (must hold before any later rung is even proposed):
`APP_MODE=shadow`, `ENABLE_LIVE_SUBMIT=false` (the pair is exercised in
`apps/bot/src/main.rs:259-265` test and validated in
`crates/arb-config/src/lib.rs:794-801`; `AppMode::allows_live_submission`
is false for Shadow at `lib.rs:200-204`).

- [ ] Config loads as shadow: startup audit/log shows shadow mode and no
      signer loaded. **APPROVAL-GATED:** any change to `SIGNER_BACKEND`,
      `SIGNER_KEYPAIR_*`, or `I_UNDERSTAND_LIVE_TRADING`
      (`crates/arb-config/src/env.rs:62-68`) — shadow needs none of them.
- [ ] PnL ledger vs on-chain reconciliation procedure is exercised:
      the ledger is a durable, idempotent, double-entry WAL+snapshot store
      (`apps/bot/src/realized_pnl_ledger.rs:1-3,139-230`; records are
      keyed by signature, conflicting duplicates fail closed at `:186-194`).
      In shadow there are **no on-chain settlements to reconcile against** —
      shadow "realized PnL" can only be simulation-expected values. The
      reconciliation checklist therefore has two stages:
      (a) shadow stage: verify ledger integrity invariants locally
      (zero-sum lines `realized_pnl_ledger.rs:118-137`, idempotent restart
      replay `:344-358`, recompute-from-raw `:83-105`) and record expected
      vs simulated-actual deviations, which the record already carries
      (`deviation_lamports`, `cost_audit` at `:66-76`);
      (b) **APPROVAL-GATED** later stage: once any live capital is approved,
      reconcile every ledger record's signature against on-chain wallet
      token deltas and fees/tips before trusting PnL numbers. Do not
      present shadow-simulated PnL as realized profit.
- [ ] Landing-rate targets from the plan: **≥80% first-block landing** and
      **<1% pre-validator reject**. Honest limitation: in pure shadow (no
      submission) true landing rate is **unmeasurable** — there is no
      transaction to land or be rejected. Shadow can only produce proxies
      (simulation success, would-be bundle eligibility, quote freshness at
      send-decision time). Treat the 80% / 1% figures as **acceptance gates
      for a future approved canary**, measured from submission-journal +
      landing-status records then, not as shadow-pass criteria that can be
      signed off today. Any canary measurement run is **APPROVAL-GATED**
      (live capital + keys).
- [ ] Feed health: WS reconnect/shard errors absent or explained; snapshot
      slot-skew rejects tracked (not silently retried into stale quotes).
- [ ] Kill-switch drill (shadow, no capital at risk): engage via marker
      file / CLI (see §6), confirm the process stops acting, clear only
      after review.
- [ ] Metrics endpoint reachable on its configured bind (see §7) and
      rendering counters; ledger file + WAL present on NVMe and backed up.

## 6. Circuit breaker + daily loss cap procedure

Mechanisms that exist in code (cite — these are the real levers):

- Kill switch (latched, manual reset): marker file path from
  `runtime.kill_switch_file` (`crates/arb-config/src/lib.rs:720`, default
  `None` at `:744`); checked each lifecycle pass
  (`apps/bot/src/lifecycle.rs:176-196`); CLI engage/reset:
  `--kill-switch-engage` / `--kill-switch-reset`
  (`apps/bot/src/main.rs:60-64`, handled in `bootstrap.rs:150-171`);
  optional auto-reset after `kill_switch_auto_reset_after_secs`
  (`apps/bot/src/bot.rs:89`, used at `lifecycle.rs:195-196`) — leave
  auto-reset disabled in shadow unless a human explicitly approves it.
- Daily loss cap: `risk.max_daily_loss_lamports`
  (`crates/arb-config/src/lib.rs:321`), env override
  `MAX_DAILY_LOSS_LAMPORTS` (`crates/arb-config/src/env.rs:91`).
  **Caution:** the default is the `UNLIMITED_CAP` sentinel
  (`lib.rs:17,358`) and the field is reset to unlimited in some profiles
  (`lib.rs:1286`) — i.e. "no cap" is the default posture outside canary.
  Setting a finite cap is a risk decision: **APPROVAL-GATED** (choose the
  lamport figure; this runbook does not pick one).
- Also relevant: max-consecutive-failures trip
  (`--max-consecutive-failures`, default 10, `main.rs:97-100`) and
  `--max-live-submits` / `--max-runtime-secs` bound a run (`main.rs:76-84`).

Procedure (shadow): 1) confirm `kill_switch_file` is configured to a path
the operator controls; 2) drill engage → verify latched stop → review logs
→ reset via CLI with a reason string; 3) record the drill in the audit log.
**APPROVAL-GATED:** engaging/resetting in any live context, and any change
to loss caps, trade-rate caps, or auto-reset behavior.

## 7. Vercel dashboard status — NOT in this repo

Plainly: **there is no frontend app in this repository.** Verified by
globbing `apps/*`: the only app directory is `apps/bot`; there is no
root `package.json` and no `apps/bot/package.json`. Therefore the source of
`solana-hft.vercel.app` is **not in this repo and cannot be fixed here**.
Any dashboard work belongs to whatever repo actually hosts that Vercel
project (**APPROVAL-GATED** — external repo/deploy access).

What the bot exposes today (the only read surface a future dashboard could
consume without code changes first):

- `apps/bot/src/metrics_server.rs`: a plain-TCP Prometheus text endpoint.
  Every connection on the bind gets `200 OK` + `render_prometheus()` body
  regardless of request path (`metrics_server.rs:52-74`); there is no path
  routing, no JSON, and no auth — the module doc says bind to loopback
  unless the network is trusted (`metrics_server.rs:10-16`). Bind comes
  from `strategy.metrics_bind` (`bootstrap.rs:665-672`); default `None`
  (`crates/arb-config/src/lib.rs:578,614`), so it is off unless configured.
  Each connection is `catch_unwind`-wrapped (`metrics_server.rs:36-41`) —
  this is why release `panic` must stay `"unwind"` (see root `Cargo.toml`).
- `apps/bot/src/realized_pnl_ledger.rs`: **file-based only** (JSON snapshot
  + `*.wal.jsonl`, `realized_pnl_ledger.rs:139-145,244-260`). No HTTP
  endpoint serves ledger records; `records()` (`:230-232`) is in-process.

Read-only metrics API a future dashboard would need (none of this exists
yet; adding it is bot-crate work, out of scope here, and **APPROVAL-GATED**
as a shared-interface change): (1) a loopback-only (or mTLS) JSON endpoint
returning ledger-derived aggregates (record count, summed
`realized_pnl_lamports`, per-day totals) instead of forcing dashboards to
parse the WAL file; (2) funnel/landing counters mirroring the Prometheus
names from `crates/arb-executor/src/metrics.rs:166` (`render_prometheus`);
(3) kill-switch/risk state (`kill_switch_engaged`,
`max_daily_loss_lamports` already exist in the Telegram snapshot struct at
`apps/bot/src/telegram_format.rs:105-123` — reuse that shape rather than
inventing a second one). Until then, a Vercel dashboard can at most scrape
the Prometheus endpoint server-side — it cannot read the ledger file.

## 8. Approval-gate summary

Mark every item below **APPROVAL-GATED** in any deployment plan derived
from this runbook: host/region provisioning and paid RPC/Jito/SWQoS
contracts; any `SIGNER_BACKEND`/`SIGNER_KEYPAIR_*` material or wallet
funding (live capital); `APP_MODE` above shadow, `ENABLE_LIVE_SUBMIT=true`,
`I_UNDERSTAND_LIVE_TRADING=1`, `JITO_BUNDLE_ENABLED=true`; finite loss/trade
caps and kill-switch auto-reset; canary landing-rate measurement; dashboard
API additions and any change to the externally-hosted Vercel project.

## 9. Risks / unverified items

- `apps/notifier` was added to workspace members in anticipation of a
  parallel worker; until its `Cargo.toml` lands, workspace-wide cargo
  commands will fail to resolve that member. Normal once the crate exists.
- Yellowstone/Geyser worker references in older docs do not match this
  checkout (file absent); feed section above reflects code as-is.
- Landing-rate targets (≥80% / <1%) cannot be validated in shadow; they are
  canary gates, not shadow evidence.
- Host sizing figures are unmeasured hypotheses pending a shadow benchmark.
