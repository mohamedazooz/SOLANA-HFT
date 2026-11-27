# Discovery, Yellowstone and WebSocket

Discover candidate pools through official Meteora DLMM Data API/indexer or program-account discovery. Treat indexer output as a candidate list only; verify pool and referenced accounts on-chain.

Per candidate pool, maintain subscriptions for:
- LbPair
- reserve X/Y token accounts
- directional BinArray accounts required by the candidate size
- BinArrayBitmapExtension when initialized/required
- mint X/Y accounts for Token-2022 extensions
- oracle/fee state and clock/epoch context required by the pinned implementation.

Prefer Yellowstone Geyser gRPC for high-rate account updates when provider filters and replay semantics are suitable. WebSocket `accountSubscribe` is fallback/secondary. HTTP RPC is for startup snapshots, gap recovery, simulation, blockhash and submission—not polling every quote.

Every update retains pubkey, owner, raw data, slot, write version if available, commitment, provider identity and receive time. On disconnect, mark affected state uncertain; replay from a supported slot or rebuild a fresh snapshot. Never assume reconnect means no updates were missed.

Do not subscribe to every bin array globally. Discover pools first, then maintain a bounded working set around active bins and expand directionally when quote traversal requires it.
