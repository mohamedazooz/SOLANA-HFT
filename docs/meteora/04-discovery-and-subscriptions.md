# Discovery and Subscriptions

Use official Meteora Data API/indexer or on-chain program-account discovery to find candidates. Indexer data is not execution truth; verify on-chain.

Subscribe to LbPair, reserves, directional BinArrays, bitmap extension if present, mints, and current fee/oracle/clock state required by the pinned implementation. Yellowstone gRPC is preferred for high-rate feeds when replay/filter semantics fit; WebSocket is fallback; HTTP RPC is for snapshots/recovery/simulation/send.

After disconnect, mark state uncertain and replay or rebuild. Never silently continue with stale state.
