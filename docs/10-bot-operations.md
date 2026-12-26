# Bot Operations Runbook

apps/bot wires the library crates to processed HTTP JSON-RPC snapshots and
sharded Solana PubSub WebSocket connections. Protocol math, risk policy and
execution decisions remain in library crates.

## Build and run

PowerShell setup:

    $env:RPC_HTTP_URL = "https://<your-rpc-endpoint>"
    $env:WS_URL = "wss://<your-primary-websocket-endpoint>"
    $env:WS_FALLBACK_URLS = "wss://<backup-1>,wss://<backup-2>"
    cargo build --release -p bot
    # Omit --config to use built-in safe defaults. Repo-root config.json is not shipped.
    # Optional shadow example: --config deploy/vps/config.shadow.example.json
    # after replacing the wallet placeholder.
    RUST_LOG=info .\target\release\bot.exe --once

Run initially in read-only or shadow. Live signing/submission remains
disabled by default. The process loads `.env` from the working directory and
ignores a leading UTF-8 BOM.

### Continuous multi-DEX scanner

The standalone scanner has an explicit watch mode and does not sign or submit:

    cargo run --release -p bot --bin scan_multi -- --watch
    cargo run --release -p bot --bin scan_multi -- --watch-seconds 120

`--watch` sets `SCAN_WATCH_SECONDS=0` for an indefinite service loop. A finite
window stops new watch work and drains the bounded quote queue before reporting.
`--watch` and `--watch-seconds` are mutually exclusive. The scanner's two
commitment levels are deliberately different (corrected 2026-12-24; the code
is the authority): HTTP route snapshots (`RPC_HTTP_URL`) are fetched at
`processed`, discovery reads use `confirmed`, and JSON-RPC PubSub account
subscriptions (`WS_URL`) run at `confirmed` — slot notifications report the
`processed` head and are used only as a liveness watermark, never mixed into
the confirmed snapshot watermark (see `run.rs` FeedEvent::Slot). The runtime is
WebSocket-only and does not include a Yellowstone/gRPC worker. HTTP
`getMultipleAccounts` batches are limited by `SCAN_HTTP_SNAPSHOT_MAX_PARALLEL`
(default 4, hard range 1..8). A 429 response cools that provider for 30 seconds;
a 403/access-denied response cools it for 5 minutes and moves to the next
configured endpoint. Transient transport errors use bounded exponential
backoff. The configured HTTP primary stays first to align snapshot context
with the primary WS feed; measured latency orders only the independent
fallbacks. Every quote still requires one provider and a coherent same-slot
snapshot; failover never merges accounts from different providers.

The conservative WebSocket layout is `SCAN_WS_SHARD_SIZE=200` and
`SCAN_WS_MAX_CONNECTIONS=4` (800 subscription slots), leaving one spare
connection on a provider tier limited to five concurrent WSS connections.
Raise these only after checking the actual provider plan and measuring
subscription stability. For Helius, the Z2 Cloudflare WSS host can be used as
an alternate network route; keep the same API-key query string. Alchemy Solana
PubSub uses its separate `streaming.alchemy.com` host (the Frankfurt regional
endpoint is `wss://solana-mainnet-fra.streaming.alchemy.com/v2/[API_KEY]`), not
the HTTP `solana-mainnet.g.alchemy.com` host. PublicNode's public WSS endpoint
is shared and rate-limited, so treat it as emergency fallback rather than a
dedicated production feed. At the watch deadline the scanner stops admitting
new live work, but keeps healthy feeds active and continues HTTP recovery until
the bounded final queue drain completes. If a WS shard remains disconnected
at the cutoff, the control loop may recover the uncertain store from a small
single Clock-sysvar HTTP anchor snapshot to establish a current watermark.
Each route is then fetched as its own complete same-provider, same-slot
`processed` HTTP snapshot; the
scanner does not resume WS-based live quoting until all shards are healthy.
At the cutoff, all tracked routes are invalidated and queued for this final
HTTP-only pass. A frozen WS slot is expected after cutoff and cannot abort the
drain; `SCAN_FINAL_DRAIN_TIMEOUT_SECONDS` bounds it (default 300 seconds,
clamped to 30..1800).

The scanner report's `route_checks_atomic` counts final unique route evaluations
that passed `SnapshotView::coherent(0)` (all quote accounts from the same slot).
`route_checks_atomic_exact_quote` is the subset that reached exact quote sizing.
Neither metric means a transaction was built, simulated, landed, or executed.

| Flag | Default | Meaning |
|---|---:|---|
| --config <PATH> | built-in safe defaults | JSON configuration file |
| --poll-ms <MS> | 1000 | Maximum wait for the next WebSocket event; it is not account polling |
| --once | off | Bootstrap and run one engine cycle, then exit |
| --max-cycles <N> | unbounded | Stop after N engine evaluation cycles |
| --max-live-submits <N> | unbounded | Sign at most N live submissions, engage the kill switch, and exit after landing confirmation. Evaluation of remaining loops in that cycle is sequential and stops at the budget. |
| --max-runtime-secs <SECS> | unbounded | Exit when the search window ends and no live submission was sent. A submission already in flight still waits up to 120 seconds for landing status. |
| --max-consecutive-failures <N> | 10 | Engage the kill switch after N consecutive failing cycles/recoveries |

RUST_LOG controls tracing (info default; debug adds per-event and per-cycle
detail). RUST_LOG=bot=debug,info keeps dependencies quiet.

## Configuration

The bot requires:
- RPC_HTTP_URL: confirmed HTTP endpoint for bootstrap/recovery, blockhash,
  simulation and submission.
- WS_URL: primary ws:// or wss:// endpoint.
- WS_FALLBACK_URLS: optional comma-separated ordered list of backup
  WebSocket endpoints.

The same keys can be placed in the JSON configuration as rpc_http_url,
ws_url and ws_fallback_urls. The config schema rejects unknown fields.
The previous streaming-provider environment variables are no longer supported.

wallet_pubkey is required for read-only and shadow modes because simulation
exercises real token accounts. In canary/production the wallet must equal the
loaded keypair's pubkey; a mismatch is a config error.

### Operations configuration

| Key | Default | Meaning |
|---|---:|---|
| `strategy.priority_fee_percentile_bps` | 7_500 | p75 of recent prioritization fees |
| `strategy.priority_fee_refresh_ms` | 1_000 | fee-sample cache TTL |
| `strategy.reconcile_every_n_cycles` | 30 | finalized reconciliation cadence; 0 disables |
| `strategy.max_reconcile_slot_delta` | 5 | tolerated local-vs-finalized lag |
| `strategy.landing_ewma_alpha_bps` | 2_000 | measured landing EWMA weight |
| `strategy.landing_min_samples` | 8 | cold-start threshold before trusting `p_land` |
| `strategy.metrics_bind` | none | optional Prometheus `host:port` |
| `risk.max_daily_loss_lamports` | 0 | 0 disables; required positive for live mainnet-beta |
| `risk.max_trades_per_minute` | 0 | 0 disables; required positive for live mainnet-beta |

Environment overrides: `MAX_DAILY_LOSS_LAMPORTS`, `MAX_TRADES_PER_MINUTE`,
`PRIORITY_FEE_PERCENTILE_BPS`, `PRIORITY_FEE_REFRESH_MS`,
`RECONCILE_EVERY_N_CYCLES`, `MAX_RECONCILE_SLOT_DELTA`, `METRICS_BIND`.

The priority fee is fetched from `getRecentPrioritizationFees` for the two
pool accounts, converted to a v1 total in lamports and capped by
`risk.max_priority_fee_lamports`. The configured
`risk.max_compute_unit_price × compute_unit_limit` remains the fallback and
the hard cap.

After submission, the bot polls `getSignatureStatuses` (direct RPC) or
`getBundleStatuses` (Jito) and records the outcome in the fee-bucketed
landing EWMA. Landed plans credit the planned net profit to the daily ledger;
failed/expired plans debit the committed cost. Both are conservative
estimates, not realized balance reconciliation.

Polling is capped at one tick per second with at most four status calls per
tick, matching Jito's documented block-engine rate limit of one request per
second per IP per region; anything beyond that would surface as 429s and stall
the landing EWMA.

Every `reconcile_every_n_cycles` the bot fetches the tracked accounts at
`finalized` commitment and compares them with the local store. A byte
mismatch at the same slot, a lag beyond `max_reconcile_slot_delta`, or a
missing key invalidates the local view and triggers a confirmed-HTTP rebuild.

## Data and engine lifecycle

1. Connect the WebSocket PubSub shards. Subscribe the configured base account
   set with accountSubscribe and keep slotSubscribe on the same commitment.
2. Fetch the initial processed account snapshot over HTTP. Run the first
   bootstrap/evaluation cycle and then enable live-feed state semantics.
3. For every account notification, update the canonical store and evaluate
   routes against the latest stored account values. The bot does not poll all
   tracked accounts in each cycle.
4. When adapter discovery returns new BinArrays or other accounts, fetch the
   new keys once over HTTP, subscribe them, then add them to the retained
   working set.
5. On disconnect, subscription failure or queue overflow, mark the state
   uncertain and stop evaluating. The WebSocket worker rotates endpoints and
   restores subscriptions.
6. After a Connected event, fetch all retained accounts again over confirmed
   HTTP RPC and atomically replace the store. Quotes resume only after a
   complete recovery snapshot succeeds.
7. Fetch clock, blockhash and block height from HTTP for engine/execution
   cycles. Simulation and submission remain separate from the account feed.

The per-account write sequence carried by this JSON-RPC feed is a local
arrival-order marker, not an on-chain write version. Account notifications do
not provide durable replay; every detected feed gap invalidates the state.

## Error classification

- Soft errors (transport failures, missing newly discovered accounts,
  unprofitable/risk rejections): logged and counted; repeated consecutive
  failures engage the kill switch.
- Incoherent loop snapshot: the bot rebuilds that loop from one processed
  HTTP snapshot. If the rebuilt bundle is still mixed-slot, that loop is
  skipped. One incoherent loop does not abort the rest of the cycle.
- Admission requires both `net_profit_raw` and landing-adjusted expected
  value to clear the configured profit floor. A least-bad negative size is
  not executable.
- Fatal errors (state uncertainty, fork regression, account-store
  integrity failures): engage the kill switch. The process never continues
  quoting from uncertain state.
- Feed loss: sets the live freshness mode off immediately. The bot pauses
  until a full confirmed HTTP recovery snapshot replaces the store.
- Backpressure: a full bounded event queue is a feed failure, not a
  reason to drop updates silently.

## Modes

- read-only: live feed + quotes; no signer and no submission.
- shadow: adds full plan accounting; still zero submissions.
- canary: live submission with loaded file keypair; require
  ENABLE_LIVE_SUBMIT=true and explicit caps in config.
- production: gated by docs/roadmap/production-gates.md; do not enable
  before every gate passes.

Signer isolation: the keypair is loaded only when the landing policy is
LiveSubmit. In every other mode the process provably holds no signing
material.

## Known scope limits (honest)

- The live feed is Solana JSON-RPC PubSub (`accountSubscribe`/`slotSubscribe`)
  at `processed` commitment with matching processed HTTP recovery. There is no
  Yellowstone/Geyser gRPC runtime, so sub-slot signals and provider-side replay
  are unavailable.
- WebSocket reconnect/fork/queue-overflow tests against multiple real
  providers and a long-running shadow soak are still required.
- Jito bundle dispatch is implemented with version-aware routing (<=1,232
  bytes: Block Engine; 1,233..4,096-byte v1: authenticated BAM DBI). DBI
  allowlisting, region/leader selection and landing evidence with production
  credentials remain unproven.
- The signer is a local file keypair, not a KMS/vault; signer isolation is
  process-level, not hardware-level.
- The Prometheus endpoint is unauthenticated. Bind it to loopback or a
  trusted network only.
- The current configured candidate loops are evaluated by the existing
  adapters and strategy; this runbook does not claim all DEX/pool modes are
  supported or profitable.
- Independent security review and explicit human approval for canary /
  production remain open.

## Telegram Dashboard, Live Prices, and Failover Controls

- **Interactive Dashboard & Alerts**: When `TELEGRAM_BOT_TOKEN` and `TELEGRAM_CHAT_ID` are set, the bot runs a non-blocking bounded alert worker and a `getUpdates` command poller supporting `/dashboard`, `/status`, `/funnel`, `/opps`, `/rejections`, `/prices`, and `/health` with inline refresh controls.
- **Hot-Path Cost Protection**: Rejected cycles record pool prices, spreads, and token-decimal formatting from cheap reserve/pool state (`depth_profile` + `mint_identity`) without executing extra swap quote probes on the critical path; cached `/prices` snapshots refresh at most once per advancing slot after cycle discovery and execution.
- **Control Chat Guard**: Interactive kill-switch commands from Telegram are restricted to chat IDs explicitly allowlisted in `TELEGRAM_CONTROL_CHAT_IDS`.
- **Zero-Wait Failover**: HTTP `429` rate-limit responses and WebSocket connection failures immediately cool down or rotate to the next configured healthy endpoint without sleeping until all backups in the pass are exhausted (`RPC_MAX_FAILURES_BEFORE_COOLDOWN=1` default).
- **Automated VPS Deployment**: `.github/workflows/deploy-vps.yml` deploys prebuilt `main` release artifacts and restarts `solana-hft.service` when `vars.VPS_DEPLOY_ENABLED == 'true'`.
