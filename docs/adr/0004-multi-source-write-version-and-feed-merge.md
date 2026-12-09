# ADR 0004 — Multi-source `write_version`, account merge, and fair feed budgeting

- **Status:** Accepted for implementation (no live-submission approval implied).
- **Date:** 2026-12-08
- **Scope:** `arb-ingestion`, `arb-state`, `arb-types` (provenance fields only), `apps/bot`
  (`feed.rs`, `lifecycle.rs`, `yellowstone_grpc.rs`, `bootstrap.rs`, `cycle.rs`).

## Context

The bot ingests account state from **three write-version semantics** that must not
be conflated:

| Source | `write_version` meaning | Set by |
|---|---|---|
| Yellowstone / Geyser gRPC | On-chain account **chain** `write_version` from the validator | `normalize_yellowstone_update` (`crates/arb-ingestion/src/yellowstone.rs`) |
| JSON-RPC WebSocket `accountSubscribe` | **Local receive-order** counter (`Bot::write_version_counter`) | `apps/bot` cycle / bootstrap paths (`cycle.rs`, `feed::apply_snapshots_round`) |
| HTTP `getMultipleAccounts` recovery | **Local monotonic** version per fetch round | same counter as WS-assigned snapshots |

JSON-RPC PubSub exposes **context slot** but not Geyser `write_version`
(`docs/roadmap/production-gates.md`, `docs/archive/reports/connection-validation-2026-11-30.md`).
Comparing a WS local counter to a gRPC chain version at the same slot is undefined and
was flagged in the P2 ordering audit (`docs/archive/reports/AUDIT-REPORT-2026-12-02.md`).

Concurrent Yellowstone + WS legs are wired today as:

- `MultiSourceNormalizer` dedupes identical `(pubkey, slot, write_version)` and tracks
  first-arrival latency (`arb-ingestion::yellowstone.rs`).
- `AccountStore::apply` breaks same-slot ties with
  `(received_at_ns, write_version)` (`arb-state/src/lib.rs`).
- `ShardedAccountFeed::next_events` drains WebSocket shards first, then **non-blocking**
  `try_recv` on the gRPC channel until `max_events` (`apps/bot/src/feed.rs`).

Without an explicit domain policy, a faster WS packet with a large local counter can
incorrectly beat a slower gRPC packet with a small chain version (or the reverse), and
gRPC can be starved when WS shards fill the per-tick event budget.

Operational intent (OD-3 in `docs/REQUIREMENTS.md`): **gRPC primary for account bytes,
WS fallback** for continuity, slot heartbeats, logs, and disconnect barriers — not a
second authoritative ordering domain.

## Decision

### 1. Tag write-version semantics (provenance)

Every `AccountUpdate` / `AccountSnapshot` carries an explicit **`WriteVersionSemantics`**
(added in `arb-types`, populated in `arb-ingestion` + `apps/bot`):

- **`Chain(u64)`** — value from Geyser; comparable only to other `Chain` values at the
  same `(pubkey, slot)`.
- **`LocalSeq(u64)`** — bot-local monotonic sequence; comparable only to other `LocalSeq`
  values from the **same** `ProviderId` at the same `(pubkey, slot)`.

Mapping rules:

| Ingress | `WriteVersionSemantics` | `ProviderId` |
|---|---|---|
| Yellowstone notice | `Chain(notice.write_version)` | `yellowstone-grpc` (or configured name) |
| WS `accountSubscribe` | `LocalSeq(counter++)` | WS endpoint shard id |
| HTTP fetch / `replace_all` | `LocalSeq(round_version)` | pooled HTTP provider id |

**Invariant:** never lexicographically compare `LocalSeq` to `Chain` for merge or dedup.
Cross-domain same-slot conflicts use §2 only.

### 2. `AccountStore` cross-provider same-slot merge

Monotonic **slot** ordering is unchanged (higher slot wins; deep rewind ⇒ fork /
`Uncertain` per existing `RPC_SLOT_LAG_TOLERANCE` rules).

For **equal slot** and **different provenance domain** (or different `ProviderId` with
both `LocalSeq`):

1. If account **data + owner** are byte-identical ⇒ accept as duplicate; keep the
   snapshot already stored (no uncertainty).
2. If bytes differ ⇒ prefer **`Chain`** over **`LocalSeq`** (gRPC primary). Apply the
   chain snapshot; emit metric `account_merge_grpc_over_local_total`.
3. If both are `Chain` and bytes differ ⇒ treat as ambiguous fork signal: mark
   `Uncertain`, reject the apply, require HTTP `replace_all` before quoting resumes.
4. If both are `LocalSeq` from different providers and bytes differ ⇒ lexicographic
   `(received_at_ns, local_seq)` wins; if `received_at_ns` equal within 1 ms, mark
   `Uncertain` (cannot pick a winner safely).

For **equal slot**, **same domain**, **same provider family**:

- Use existing tie-break: reject when
  `(received_at_ns, seq) <= (existing.received_at_ns, existing.seq)`.
- `replace_all` batch merge keeps the maximum `(slot, domain-aware seq, received_at_ns)`
  per key using the same rules (not raw `u64` compare across domains).

`MultiSourceNormalizer` dedup key becomes:

- `Chain`: `(pubkey, slot, Chain(wv))`
- `LocalSeq`: `(pubkey, slot, provider_id, LocalSeq(seq))`

so a gRPC chain update and a WS local update at the same slot are **not** mistaken for
duplicates unless bytes match and normalizer coalesces via §2.1.

### 3. Fair WS / gRPC event budgeting in `ShardedAccountFeed::next_events`

Per-tick budget: `max_events` (from `strategy.max_feed_events_per_tick` / lifecycle poll).

**Reserved shares** (configurable, defaults shown):

| Field | Default | Meaning |
|---|---:|---|
| `feed.grpc_event_reserve_min` | 4 | Minimum gRPC account events attempted each tick |
| `feed.ws_event_reserve_min` | 4 | Minimum WS events across shards each tick |
| `feed.grpc_event_reserve_bps` | 3_000 | Up to 30% of `max_events` for gRPC after mins |

Algorithm each `next_events` call:

1. `grpc_cap = max(grpc_event_reserve_min, max_events * grpc_event_reserve_bps / 10_000)`.
2. `ws_cap = max_events.saturating_sub(grpc_cap).max(ws_event_reserve_min)`.
3. **Round-robin** WS shards for up to `ws_cap` events (first shard may block up to
   `timeout`; others zero-wait), matching ADR 0002 batching barriers.
4. Fill up to `grpc_cap` from `grpc_updates` via `try_recv` (non-blocking).
5. If combined count `< max_events` and WS still has backlog, spend remaining budget on
   WS round-robin; else spend on gRPC.

Metrics: `feed_events_ws_total`, `feed_events_grpc_total`, `feed_tick_budget_exhausted_total`.

Disconnect / `FeedEvent::Disconnected` ordering barriers from ADR 0002 are unchanged;
budget fairness must not reorder events across a barrier.

### 4. gRPC primary + WebSocket fallback (operations)

Transport ownership stays in `apps/bot` (AGENTS.md #4).

| Mode | Behavior |
|---|---|
| **gRPC configured + healthy** | Account bytes prefer `Chain` snapshots; WS stays subscribed for slots, logs, health, and fallback bytes. |
| **gRPC disabled or worker failed to link** | WS-only path; local `LocalSeq` only; log once at warn. |
| **gRPC stale** (no account event for `grpc_stale_ms` while WS advances slot) | Degrade to WS-primary for bytes; metric `grpc_stale_fallback_total`; do not halt until WS also unhealthy or store uncertain. |
| **Both unhealthy** | `FeedState` → `Degraded` / `Halted`; HTTP `replace_all` recovery (ADR 0003, `FeedState` in `feed.rs`). |

Configuration (`arb-config` / env):

| Field | Default | Meaning |
|---|---:|---|
| `GRPC_ENDPOINT` | empty | Optional Yellowstone URL (`http(s)://`) |
| `GRPC_TOKEN` | empty | Optional `x-token` |
| `feed.grpc_stale_ms` | 2_000 | Staleness before WS-primary fallback |
| `feed.grpc_event_reserve_min` | 4 | See §3 |
| `feed.ws_event_reserve_min` | 4 | See §3 |
| `feed.grpc_event_reserve_bps` | 3_000 | See §3 |

Environment overrides: `GRPC_ENDPOINT`, `GRPC_TOKEN`, plus `FEED_GRPC_*` mirrors of the
`feed.*` fields.

**Live mainnet-beta** does not require gRPC, but OD-3 recommends gRPC primary; shadow
runs must document which leg supplied first arrival (`MultiSourceNormalizer::stats`).

## Consequences

- Quote hot path gains no HTTP; merge and budgeting run in ingestion/state only.
- Tests must cover: cross-domain same-slot identical bytes, chain-over-local preference,
  dual-chain conflict ⇒ uncertain, fair budgeting under saturated WS, gRPC stale fallback.
- Existing snapshots without `WriteVersionSemantics` migrate as `LocalSeq` until backfill
  in bootstrap (one release).
- Until §1–§3 are fully coded, operators must treat WS `write_version` as **non-chain**
  and avoid dual-provider shadow comparison without normalized stats — this ADR is the
  contract for the hardening work (Phase 4 in `docs/roadmap/layering-execution-plan.md`).
- Does not approve live submission; production gates in `docs/roadmap/production-gates.md`
  still apply.

## Rejected alternatives

- **Single global `u64` counter for all sources:** simple but destroys chain provenance and
  breaks Geyser dedup semantics.
- **Prefer WS when it arrives first regardless of domain:** violates gRPC-primary OD-3 and
  keeps local sequence in charge of canonical state.
- **Compare `write_version` across providers at same slot:** audit-confirmed undefined
  when mixing PubSub local seq with Geyser chain version.
- **Block all WS account events when gRPC is enabled:** removes fallback and slot/log
  multiplexing; one transport failure would halt quoting.
- **Unlimited gRPC `try_recv` after WS fills budget:** starves WS control events and
  violates fair budgeting under burst load.