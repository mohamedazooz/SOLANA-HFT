# Bot Operations Runbook

apps/bot wires the library crates to confirmed HTTP JSON-RPC and one live
Solana PubSub WebSocket connection at a time. Protocol math, risk policy and
execution decisions remain in library crates.

## Build and run

PowerShell setup:

    $env:RPC_HTTP_URL = "https://<your-rpc-endpoint>"
    $env:WS_URL = "wss://<your-primary-websocket-endpoint>"
    $env:WS_FALLBACK_URLS = "wss://<backup-1>,wss://<backup-2>"
    cargo build --release -p bot
    RUST_LOG=info .\target\release\bot.exe --config config.json

Run initially in read-only or shadow. Live signing/submission remains
disabled by default.

| Flag | Default | Meaning |
|---|---:|---|
| --config <PATH> | built-in safe defaults | JSON configuration file |
| --poll-ms <MS> | 1000 | Maximum wait for the next WebSocket event; it is not account polling |
| --once | off | Bootstrap and run one engine cycle, then exit |
| --max-cycles <N> | unbounded | Stop after N engine evaluation cycles |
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

## Data and engine lifecycle

1. Connect one WebSocket PubSub client. Subscribe the configured base account
   set with accountSubscribe and keep slotSubscribe on the same socket.
2. Fetch the initial confirmed account snapshot over HTTP. Run the first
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

- The WebSocket feed and reconnect/resnapshot orchestration are wired into the
  bot, but end-to-end reconnect/fork/queue-overflow tests against multiple
  real providers and a long-running shadow soak are still required.
- Submission uses the existing RPC send path. Jito bundle / TPU submission
  remains a separate scope item unless explicitly enabled and verified.
- The current configured candidate loops are evaluated by the existing
  adapters and strategy; this runbook does not claim all DEX/pool modes are
  supported or profitable.
