# Layering execution — agent roster | روستر الوكلاء

**Group:** `layering-execution`  
**Plan:** [`PLAN.md`](PLAN.md)

## الوكلاء الأربعة | Four agents

| # | Badge | Cursor `name` | File | مراحل أساسية | Phases |
|---|-------|---------------|------|--------------|--------|
| 1 | **L1** | `layering-ingest-state` | `.cursor/agents/layering/01-ingest-state.md` | 1، 4، 5 (دمج state/feed) | Ingest, `AccountStore`, fair WS/gRPC merge |
| 2 | **L2** | `layering-geyser-client` | `.cursor/agents/layering/02-geyser-client.md` | 4 (gRPC primary) | `geyser` feature, `yellowstone_grpc.rs` |
| 3 | **L3** | `layering-pool-venue` | `.cursor/agents/layering/03-pool-venue.md` | 3، 4 | `PoolBundleCache`, حوضان same/cross venue |
| 4 | **L4** | `layering-qa-ops` | `.cursor/agents/layering/04-qa-ops.md` | 5، 6 | Tests, CI, canary runbooks (no live submit) |

## تمييز الملكية | Ownership at a glance

```text
L1 ingest-state  → arb-ingestion, arb-state, apps/bot/feed.rs, lifecycle
L2 geyser-client   → apps/bot/geyser_impl.rs, yellowstone_grpc.rs, --features geyser
L3 pool-venue      → apps/bot/pool_bundle.rs, cycle.rs discovery, universe.rs
L4 qa-ops          → tests/**, .github/workflows, docs/runbooks, deploy/vps shadow
```

## Handoffs

| From | To | Topic |
|------|-----|--------|
| L2 | L1 | Normalized updates, `MultiSourceNormalizer`, feed budgets |
| L3 | L1 | `loop_tracked_key_union`, bundle coherence / refresh |
| L3 | L2 | `tracked_keys` for gRPC subscription |
| L1–L3 | L4 | Verification commands, runbook updates |

## Legacy names (do not use)

Removed flat files: `solana-ingest-state`, `solana-geyser-client`, `solana-pool-venue`, `solana-qa-ops`.
Use the `layering-*` names above.