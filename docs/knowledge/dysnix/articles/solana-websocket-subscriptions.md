# Solana WebSocket subscriptions (RPC Fast)

**Tags:** `WebSocket`, `RPC`, `Yellowstone gRPC`, `Solana HFT`

**Source:** https://rpcfast.com/blog/solana-websocket-subscriptions  
**Author:** Olha Diachuk. **Published:** 2026-06-24. **Updated:** 2026-11-06. **Retrieved:** 2026-12-08.  
Summary only. This page is the one RPC Fast article that still treats JSON-RPC PubSub as a production ingestion path.

## What the article argues

Polling is the wrong way to notice a change inside a ~400 ms slot. PubSub is the notification path. The client should pick the narrowest method:

| Workload | Method the page recommends |
| --- | --- |
| Wallet balances | `accountSubscribe` (token accounts, not only the wallet address) plus `signatureSubscribe` |
| Swap and mint detection | `logsSubscribe` as a signal, then decode elsewhere |
| Landing tracking | `signatureSubscribe`, which expires after the notice |
| Explorers | `blockSubscribe` plus `slotSubscribe`, with HTTP backfill |
| Node health | `slotSubscribe`, `rootSubscribe`, `slotsUpdatesSubscribe` |

`processed` is earliest, `confirmed` is the default it recommends for consumer wallets, `finalized` is for settlement certainty. Mixing processed and finalized in one view is called a pitfall.

Operational rules that match this repo’s written WebSocket design: keep state outside the socket handler, assume duplicates (idempotent on signature and slot), assume gaps, store the last slot, reconnect, restore subscriptions, backfill with HTTP. Unfiltered `programSubscribe` is called a volume trap. Reconnect storms need a limit.

It says WebSocket stops fitting when the job is the whole chain or more than about 50 programs, because of bandwidth and per-filter overhead. The comparison table prints WebSocket latency 100–300 ms and Yellowstone under 50 ms, and calls gRPC “guaranteed delivery / backfillable.” Those latency bands are the same **unverified** pair already in [OUTDATED_AND_UNVERIFIED_CLAIMS.md](../OUTDATED_AND_UNVERIFIED_CLAIMS.md). “Guaranteed” is marketing. gRPC is not a delivery guarantee.

Plan caps printed here: WebSocket concurrent connections 1 (Start), 10 (Focus), 20 (Stream), 50 (Aperture). Yellowstone streams “up to 10” on Stream and “up to 25” on Aperture. The free-tier note elsewhere in this tree says 3 subscriptions on Start. Connections and subscriptions are different units. Do not collapse them into one number. TxStream “without simulation” is placed on the **Velocity** plan in this article and on **Stream** in [solana-swqos-staked-connections.md](solana-swqos-staked-connections.md). Product names drift across pages fetched the same day.

Aperture prediction “~95%, +791 µs” is repeated again. Still unverified.

No complete client was copied. The page names the standard PubSub methods.

## Mapping onto SOLANA-HFT

This bot’s live path is confirmed `accountSubscribe` and `slotSubscribe` on a bounded account set, with HTTP snapshots after a gap. That is inside the workload this page still assigns to WebSocket. It is not the “entire chain or 50 programs” case the page uses as the gRPC trigger.

Replacing WebSocket because other Dysnix articles call it obsolete stays **rejected**. Copying the 100–300 ms figure into a latency budget stays **rejected**. Adding Yellowstone because this table prints “guaranteed” stays **future-only**.

`logsSubscribe` as the bot’s pool feed is **not** adopted. This repo reads account bytes, not log lines, so a quote does not depend on decoding vendor log text.
