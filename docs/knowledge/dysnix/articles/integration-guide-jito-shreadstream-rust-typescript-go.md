# Jito ShredStream client guide (RPC Fast)

**Tags:** `ShredStream`, `Yellowstone gRPC`, `RPC`, `Solana HFT`

**Source:** https://rpcfast.com/blog/integration-guide-jito-shreadstream-rust-typescript-go  
The slug spells “shreadstream”. That is the URL.  
**Published:** 2025-12-18. **Updated:** 2026-07-16. **Retrieved:** 2026-12-08.  
Summary only. Code samples on the page were **not** copied.

## What the article argues

ShredStream is an early ordered-entry feed, not a database and not a replacement for Geyser or HTTP history. The page’s own FAQ says wallets, explorers, and most SaaS products do not need it. It names HFT, aggressive market making, copy trading, and risk as the cases where it might pay.

Language split:

| Language | What the page points at | Role it assigns |
| --- | --- | --- |
| Rust | `solana-stream-sdk` (Validators DAO), wrapping `jito-labs/mev-protos`, decode to `solana_entry::entry::Entry`. Optional `solana-streamer-sdk` for Pump.fun and Raydium | Ingest |
| TypeScript | `@validators-dao/solana-stream-sdk` and `@validators-dao/solana-shreds-client` (NAPI to Rust) | Downstream only, not the browser and not the hot ingest loop |
| Go | Generated clients from `shredstream.proto`. Examples named: cheap-dev/jito-sdk, Prophet-Solutions/jito-sdk, bloXroute mev-protos-go | Heartbeats, routing, backpressure |

Public links named, not cloned: https://github.com/jito-labs/mev-protos (`shredstream.proto`), https://github.com/ValidatorsDAO/solana-stream, https://crates.io/crates/solana-stream-sdk, the two npm package names above.

Operational points that are ordinary stream hygiene, not a reason to add the feed: heartbeats on a separate task using the TTL from `HeartbeatResponse` instead of a hardcoded interval, bounded queues, shed policy, thin ingest that publishes one internal stream, strategies in another process, measure p50/p99 from the bot’s own region. It says `Processed` is the default commitment for this feed and that confirmation tracking stays in the client. That commitment is **rejected** for this repo’s quotes.

The latency claim that does not fit the other pages: traders “receiving transactions ~2 minutes earlier” through direct ShredStream than through Yellowstone on the same node, cited to `docs.rpcfast.com` (not fetched). Every other RPC Fast page in this batch talks about microseconds to a few hundred milliseconds. A two-minute gap is a different claim and is **unverified**. Do not use it.

Kubernetes plus PredictKube “to keep p99 under 50 ms” is Dysnix hosting language. It is not a deployment requirement here.

## Mapping onto SOLANA-HFT

No crate from this guide is added. `arb-*` protocol crates must not gain an HTTP or streaming client. ShredStream remains **future-only**, and only if a human approves a second feed. Production account updates stay WebSocket.

The useful sentence on the page is the boundary: shreds are an early signal, and dropping Geyser or RPC history at the same time leaves no backfill. That agrees with this repo’s rule that a stream gap is closed with an HTTP snapshot, not with hope that the socket replayed.
