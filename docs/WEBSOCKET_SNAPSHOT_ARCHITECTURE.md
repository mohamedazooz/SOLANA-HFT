# WebSocket Ingestion & Immutable Slot-Snapshot Architecture

## 1. WebSocket-Only Live Transport (`crates/arb-ingestion/src/data_feed.rs`)
Live market state arrives exclusively over JSON-RPC WebSockets via `SolanaWebSocketProvider` (gRPC / Yellowstone network transport is intentionally absent):
- **Multiplexed Streams:** A dedicated Tokio worker manages `PubsubClient` subscriptions for:
  - `accountSubscribe` (`UiAccount` payloads -> `FeedEvent::Account` / `FeedEvent::AccountBatch`)
  - `slotSubscribe` (monotonic cluster progress -> `FeedEvent::Slot { slot }`)
  - `logsSubscribe` (telemetry only -> `FeedEvent::ProgramLogs`)
- **Explicit Subscription Ack:** `Subscribe` and `SubscribeLogs` block on per-key / per-program registration; failed `logsSubscribe` requests return `Err` instead of caching unsubscribed program IDs.
- **Bounded Channel & Endpoint Failover:** Emits `FeedEvent::Disconnected` when a socket closes, rotates through backup WS URLs with exponential backoff, and emits `FeedEvent::Connected` once retained subscriptions are re-installed. Consumers must treat `Disconnected` as state invalidation and rebuild atomically via HTTP `getMultipleAccounts`.
- **Content-Aware Deduplication (`IngestionPipeline`):** `DedupTracker` rejects older `(slot, write_version)` updates and suppresses byte-identical intra-slot re-deliveries (`duplicates_dropped` counter tracked via `publish_deduped`).

## 2. Canonical Store & Lock Consistency (`crates/arb-state/src/lib.rs`)
`AccountStore` maintains the authoritative state map:
- **Ordered Locking:** `apply()` and `replace_all()` update `snapshots` and `head_slot` under coordinated write-lock scoping before dropping locks so readers cannot observe an updated `head_slot` ahead of its corresponding account snapshot (or vice versa).
- **Slot Heartbeat Propagation (`observe_slot`):** Advances `head_slot` monotonically on `FeedEvent::Slot` events in `apps/bot/src/lifecycle.rs`.
- **Fork Regression Guard:** Rejects incoming `(slot, write_version)` regressions by marking `uncertain = true` and `live_feed_active = false`, halting quoting until an atomic HTTP recovery (`replace_all`) completes.

## 3. Immutable `SnapshotView` & Finalized Reconciliation
- **Per-Cycle Coherence:** `SnapshotView::coherent(max_slot_skew)` ensures every account snapshot read during quoting (`LbPair`, `BinArray`s, `BinArrayBitmapExtension`, `Mint`s, `Reserve`s) satisfies slot consistency and zero missing keys.
- **Finalized State Reconciliation (`apps/bot/src/cycle.rs` & `crates/arb-state/src/reconcile.rs`):** Periodically compares cached store accounts against finalized RPC ground truth; `CycleState` tracks consecutive divergence events (`Ok(false)`) and trips the runtime `KillSwitch` at `>= 3` consecutive divergences.
- **Confirmed-Safe Balance Ledger (`apps/bot/src/transaction_reconciliation.rs` & `realized_pnl_ledger.rs`):** Parses Solana Transaction v1 `getTransaction(..., maxSupportedTransactionVersion: 1)` metadata and requires `message.transactionConfig`; it measures exact SOL + wallet-wide SPL token deltas from the V1 static account-key list and enforces idempotent `RealizedPnlLedger` recording without double-counting fees. Legacy/V0 `loadedAddresses` are not accepted.
