# Yellowstone gRPC

**Tags:** `Yellowstone gRPC`, `RPC`, `WebSocket`

## What it is

Yellowstone is an open-source gRPC service on Solana’s Geyser plugin interface, associated with Triton One. It streams accounts, transactions, slots, blocks, and entries **after the validator replays them**, using protobuf over HTTP/2. Server-side filters avoid shipping every account. Clients can send a ping so a load balancer does not drop an idle stream. Several vendors describe a `from_slot` argument so a reconnect can ask for updates starting at an older slot.

Dysnix and RPC Fast repeat that description (S5, S6, S11, S13). The upstream repository was **not** cloned this session, and Solana MCP did not load. Class: **partially verified** (the product is real and widely documented; filter limits below are RPC Fast’s SaaS policy, not the upstream protocol).

## Where it sits versus WebSocket

| | WebSocket PubSub | Yellowstone |
| --- | --- | --- |
| When | After RPC serialization of a notification | After replay, from the Geyser hook, before the JSON-RPC layer |
| Encoding | JSON text | Protobuf |
| Filters | Per subscription method | Account, owner, transaction, and similar filters on one stream |
| Gap fill | None | `from_slot` if the provider enables it |
| Commitment | This repo uses confirmed | Providers advertise processed, confirmed, and finalized |
| Write version | Not in the JSON-RPC notification | Geyser account updates can carry the chain `write_version` |

ADR 0004 in this repo is written for that `write_version`. The worker that would subscribe is intentionally not linked (`apps/bot/src/yellowstone_grpc.rs`). Configuring `GRPC_ENDPOINT` today logs an error and leaves ingestion on WebSocket. **Do not document Yellowstone as an approved production feed.**

## RPC Fast packaging (conflicting)

Pricing page S10, fetched 2026-12-08:

- Not on Free or Focus.
- Stream bundle: **5** Yellowstone subscriptions, bundle shown as **$314/mo** (quarterly line $942).
- Velocity: 10. Aperture: 15.
- À la carte: **$269/mo** for the base Yellowstone product (quarterly $807), **+$67/mo** per extra 5 streams, self-serve max 50.
- 1-hour dashboard trial, no card, limited trials per product. That is a **trial**, not a free tier.

Streaming page S11, same retrieval date:

- “From **$299** a month for 5 streams”, extra 5 for **$75**, included in Stream / Velocity / Aperture.
- Commitment processed through finalized.
- Empty match-everything filters are rejected for accounts, transactions, and transaction status. Block filters need `account_include`.

Shreds article S13, updated 2026-10-29:

- Stream plan “up to 10” streams and Aperture “up to 25”.
- SaaS filter policy: one filter of each type, up to 10 pubkeys, up to 2 data slices, block filters disabled.
- Dedicated nodes: Yellowstone included, no SaaS filter cap.

Provider comparison S9, prices checked by the author on 2026-10-27:

- “Yellowstone from Stream, **$249/mo**”.

These cannot all be the current offer. Class: **outdated** wherever they disagree with each other. Re-read the dashboard before any purchase. None of them is required for this repo.

## Latency claims

“50–100 ms faster than WebSocket” (HFT article) and “sub-50 ms” (MEV article) are **unverified**. The same vendor’s later benchmark says a shred decoder beat Yellowstone by about **5 ms median** on one filtered account, which is a different comparison (shred vs Geyser, not Geyser vs WebSocket). Do not add those numbers.

## Repo rule

If a future change links a subscriber, it still must:

- stay out of protocol crates;
- tag `WriteVersionSemantics::Chain` and never compare it to the WebSocket local sequence (ADR 0004);
- fail closed when the stream stalls;
- keep WebSocket as the production account path until a human approves a different ingestion design.

That work is **future-only**. This knowledge pass does not implement it.
