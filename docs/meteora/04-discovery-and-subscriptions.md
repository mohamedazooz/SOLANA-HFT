# Discovery and Subscriptions

Use the official Meteora Data API/indexer or on-chain program-account
discovery to find candidates. Indexer data is a candidate list only; verify
the pool and referenced accounts on-chain.

Subscribe over the bot's single Solana JSON-RPC WebSocket connection to:
- LbPair
- reserve X/Y token accounts
- directional BinArrays required by the candidate size
- BinArrayBitmapExtension when initialized/required
- mint X/Y accounts for Token-2022 extensions
- current fee/oracle/clock state required by the pinned implementation

The live transport uses accountSubscribe (base64, confirmed commitment)
multiplexed by one PubSubClient. HTTP RPC is used for startup snapshots,
newly discovered accounts, recovery after a feed gap, simulation and
transaction operations. Do not poll the same accounts on every quote cycle.

After disconnect, mark state uncertain, restore subscriptions on the next
healthy endpoint, then rebuild the full retained account set from confirmed
HTTP snapshots before quoting. Never silently continue with stale state.

Do not subscribe to every BinArray globally. Expand the bounded working set
directionally when quote traversal requires it.
