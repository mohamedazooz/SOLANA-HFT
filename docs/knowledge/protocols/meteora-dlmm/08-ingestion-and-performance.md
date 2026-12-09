# Ingestion and performance

The production read path for DLMM state is Solana JSON-RPC WebSocket
`accountSubscribe`, owned by `arb-ingestion`. Protocol crates do not open
sockets. Yellowstone gRPC and shreds are comparison-only. This research does
not add a gRPC client to the quote or execution path.

## What must be fresh for a DLMM quote

| Account | Why |
| --- | --- |
| LbPair | Active id, fee parameters, volatility, bitmap, activation, status |
| Bin arrays covering the direction | Output inventory and stored price |
| Bitmap extension | Only when the walk leaves the internal bitmap (`-512..=511`) |
| Mint X and mint Y | Token program and epoch transfer fee |
| Clock | Unix time for the volatility window, slot for activation, epoch for transfer fee |

Reserves and the oracle are required to build the swap. A reserve change
without a bin-array change is not enough to recompute output. The bin array
is the inventory.

`accountSubscribe` (Solana docs, retrieved 2026-12-08,
https://solana.com/docs/rpc/websocket/accountsubscribe):

- Method params: base-58 pubkey, optional config.
- `commitment`: `processed`, `confirmed`, or `finalized`. **Default is
  `finalized` when omitted.**
- Notification: `accountNotification` with `context.slot` and account lamports
  plus data.
- Encoding `base64` is the practical choice for raw account bytes. The docs
  also list `base58`, `base64+zstd`, `binary`, and `jsonParsed`.

`VERIFIED_IN_DOCUMENTATION`. The project feed sets
`CommitmentConfig::confirmed()` at `crates/arb-ingestion/src/data_feed.rs`
lines 586 and 643 (`VERIFIED` in this repository, not on a live socket in
this pass). Confirmed is faster than the protocol default and slower than
`processed`. Finalized reconciliation stays a separate path, as the root
README describes. Do not drop `confirmed` back to the server default.

One WebSocket connection can hold many `accountSubscribe` subscriptions
(Solana pubsub model; Helius documents the same). Subscriptions still need
an explicit unsubscribe on shutdown. Slot skew between the pair and its bin
arrays must fail the quote (`SnapshotView::coherent`) rather than mix slots.

## Latency classes (comparison only)

| Feed | What it is | Role here |
| --- | --- | --- |
| `accountSubscribe` | Executed account writes at a chosen commitment | Production ingestion |
| Yellowstone / Geyser gRPC | Plugin stream of account and transaction updates from a node that runs the plugin | Not part of the DLMM quote path. Code exists under `arb-ingestion` and an untracked `apps/bot/src/yellowstone_grpc.rs`. Do not extend it in this task |
| Shreds | UDP shreds before replay | Earlier than executed state. A shred is not a decoded LbPair. Using it as pool state would quote un-replayed bytes |

No latency benchmark was run in this pass. Do not treat vendor "1.5x–2x"
claims as measurements of this bot.

## Provider prices observed 2026-12-08

These are list prices, not a contract and not this repo's current bill.
Re-check before buying.

### Helius

Source: https://www.helius.dev/pricing (page fetched) and credit/WebSocket
doc snippets. `THIRD_PARTY` vendor pages, primary for Helius's own numbers.

| Plan | Monthly | Credits | RPC RPS | Mainnet LaserStream gRPC | Raw shreds |
| --- | --- | --- | --- | --- | --- |
| Free | $0 | 1M | 10 | Devnet only | Not included ($1,000/IP listed) |
| Developer | $49 | 10M | 50 | Devnet only | $1,000 per IP |
| Business | $499 | 100M | 200 | Yes | $1,000 per IP |
| Professional | $999 | 200M | 500 | Yes | $800 per IP |

Helius documents LaserStream WebSocket (standard Solana methods, including
`accountSubscribe`) at 2 credits per 0.1 MB uncompressed, and a 1 credit
charge to open a connection. Stated connection caps in the FAQ snippet:
Free 5, Developer 150, Business 250, Professional 1,000. `sendBundle` starts
on Business (5/s). Developer has no `sendBundle`.

Standard HTTP RPC is described as 1 credit per call, with
`getProgramAccounts` at 10. That makes account discovery expensive relative
to a single account read. Prefer known pubkeys and PDAs over program scans.

### QuickNode and Triton

Source: QuickNode blog "Best Solana RPC Providers (2026)", 30 Apr 2026.
`THIRD_PARTY_REFERENCE`. QuickNode's own pricing page was not fully fetched.
Triton's site was not fetched. Treat the blog as a secondary snapshot.

| Provider | Entry figure in that blog |
| --- | --- |
| QuickNode Build | $49/month, 80M credits, 50 RPS. Blog says standard Solana methods are 30 credits each |
| Triton One | No ongoing free tier in the blog. PAYG from $125 prepaid. Standard RPC $10 per million calls plus $0.08/GB. Streaming listed as bandwidth-priced |

Helius's marketing comparison on its own pricing page (webhooks, indexing)
is Helius copy. It was not used as a fact about QuickNode.

## Implications for this bot

- WebSocket account subscriptions at `confirmed`, keyed by pool, mints, and
  the bin arrays the direction actually needs, match the quote inputs.
- gRPC mainnet on the Helius list price starts at the Business plan. That
  is a purchasing fact, not a reason to put gRPC on the hot path.
- Shred delivery is a four-figure add-on and still requires replay before a
  quote.
- Bin-array fan-out dominates bandwidth: each array holds 70 bins. Subscribe
  to the arrays the bitmap says are live, and drop arrays the direction
  cannot reach.
