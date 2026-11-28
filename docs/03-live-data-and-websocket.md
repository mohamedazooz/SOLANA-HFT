# Discovery, Live Data Feeds and WebSocket

Discover candidate pools through official Meteora DLMM Data API/indexer or program-account discovery. Treat indexer output as a candidate list only; verify pool and referenced accounts on-chain.

Per candidate pool, maintain subscriptions for:
- LbPair
- reserve X/Y token accounts
- directional BinArray accounts required by the candidate size
- BinArrayBitmapExtension when initialized/required
- mint X/Y accounts for Token-2022 extensions
- oracle/fee state and clock/epoch context required by the pinned implementation.

## Data feed abstraction

`arb_ingestion::DataFeedProvider` (crates/arb-ingestion/src/data_feed.rs) is the push-based feed contract: subscribers name the accounts they care about and pull normalized `AccountUpdate`s with a bounded wait (`next_update` returns `Ok(None)` when the feed is quiet; delivered errors are terminal).

Backends:

- **Yellowstone gRPC (Geyser)** — behind the `geyser` feature (`yellowstone_grpc_client` 13.5.1, proto 12.7.0). A dedicated worker thread owns a current-thread tokio runtime and the two-way gRPC stream. `subscribe`/`unsubscribe` push filter deltas onto the live stream, so the subscription set can grow (e.g. newly discovered BinArrays) **without reconnecting**. Account updates map to `AccountUpdate { pubkey, owner, data, slot, write_version, provider, received_at_ns }` at `Processed` commitment.
- **DoubleZero Edge multicast** — integration point only. No vendor SDK is published for a Rust client yet, so no stub code ships in this crate; the `DataFeedProvider` trait is the seam it plugs into.

Jito ShredStream is **sunset** — do not add a ShredStream backend.

WebSocket `accountSubscribe` remains fallback/secondary. HTTP RPC is for startup snapshots, gap recovery, simulation, blockhash and submission — not polling every quote.

Every update retains pubkey, owner, raw data, slot, write version if available, commitment, provider identity and receive time. On disconnect, mark affected state uncertain; replay from a supported slot or rebuild a fresh snapshot. Never assume reconnect means no updates were missed.

Do not subscribe to every bin array globally. Discover pools first, then maintain a bounded working set around active bins and expand directionally when quote traversal requires it.
