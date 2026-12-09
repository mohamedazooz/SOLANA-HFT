# WebSocket and streaming

**Tags:** `WebSocket`, `RPC`, `Solana HFT`

## What this repo uses

Live accounts and slots: Solana JSON-RPC PubSub over WebSocket only.

- `accountSubscribe` with base64 data, **confirmed**.
- `slotSubscribe` on the same socket as a liveness signal, not as a proof that every account notification arrived.
- `logsSubscribe` for telemetry.
- Bounded queue. Overflow, socket loss, or subscribe failure marks the store uncertain and forces an HTTP snapshot before quoting resumes.
- `WS_URL` plus ordered `WS_FALLBACK_URLS`. Query secrets are redacted in logs.
- There is no replay cursor. A new socket does not backfill missed notifications.

Source: `docs/03-live-data-and-websocket.md`, `docs/WEBSOCKET_SNAPSHOT_ARCHITECTURE.md`.

## What Dysnix says about the same API

HFT article (2026-10-28) lists `accountSubscribe`, `logsSubscribe`, `slotSubscribe`, and `blockSubscribe`. It says standard WebSockets are typically **150–300 ms** behind the on-chain event, and that they are acceptable for monitoring or as a fallback, not as the feed for a first-in-slot strategy. Class: **marketing / unverified latency**. No packet capture was published in the pages we read. The qualitative point is still useful: PubSub is best-effort and sits behind replay on a normal RPC.

The same article cites an RPC Fast slot-subscribe test in Frankfurt: first on **66%** of slots versus another provider, **257** observations, three runs; when the other side won, the lead was **6–11 ms**. Class: **unverified** vendor A/B. It is about who is first between two WebSocket providers, not about WebSocket versus shreds.

S13 (updated 2026-10-29) puts standard HTTP/WebSocket **after** network propagation, JSON, weak filters, low client complexity. It recommends WebSocket or HTTP for wallets, dashboards, and low-rate bots, and as the correctness/backfill leg next to a faster stream.

That combination (fast signal + WebSocket or HTTP for confirmed bytes) is the only streaming idea that fits this repo without changing the production feed. Today the “confirmed bytes” leg **is** the WebSocket feed plus HTTP recovery. A future shred signal would be an extra input that still cannot quote until confirmed state is coherent. It is not approved.

## RPC Fast WebSocket caps (pricing page, 2026-12-08)

| Plan (as printed) | WebSocket subscriptions |
| --- | --- |
| Free | 3 |
| Focus | 20 |
| Stream | 50 |
| Velocity | 100 |
| Aperture | 150 |

The streaming page also says SaaS endpoints do **not** support the `all` and `allWithVotes` WebSocket filters.

Three subscriptions cannot cover a two-pool route (pair, bin arrays, bitmap, vaults, mints, Kamino reserve, second DEX). The free tier is not a production ingest endpoint for this bot. A paid cap of 20–150 might cover a **bounded** set and might not. This repo shards sockets specifically because one `accountSubscribe` connection is a quota and a blast-radius problem. Any provider, free or paid, must be measured against the working set and must fail closed. Do not raise the working set to fit a vendor plan.

## Helius WebSocket (competitor, 2026-12-08 search)

Helius documents LaserStream WebSocket on the free plan: standard Solana methods, **5** connections, **1,000** subscriptions per connection, credits metered for stream bytes (snippets said 2 credits per 0.1 MB, and a blog described a later 20 credits/MB rate). Enhanced `transactionSubscribe` is not on the free plan in those snippets. Mainnet gRPC is not on Free.

That is a larger subscription budget than RPC Fast’s free 3. It is still a metered third party, not a reason to hardcode Helius, and not a replacement for the fail-closed snapshot rule. Devnet public WebSocket remains appropriate for tests that the repo already runs (`devnet_ws_smoke` is mentioned in `docs/GITHUB_ACTIONS.md`).

## Filters and gaps

Yellowstone’s `from_slot` replay, described by Dysnix, does not exist on Solana PubSub. This repo’s answer to a gap is already specified: mark uncertain, HTTP `getMultipleAccounts`, atomic replace. Do not “fix” gaps by ignoring them when a WebSocket reconnects.

`blockSubscribe` is listed by Dysnix and is **not** part of this bot’s feed. Full blocks are the wrong shape for a bounded account store.
