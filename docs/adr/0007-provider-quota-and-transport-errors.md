# ADR 0007: Proactive provider quota management and typed transport errors

- Status: Accepted
- Date: 2026-12-20

## Context

The provider layer had three separate mechanisms, none of which is a quota
manager:

- `WeightedRotation` (scanner) only assigns WebSocket shards to endpoints
  proportionally; it performs no request accounting.
- `PooledRpcTransport` applied reactive per-endpoint cooldowns after
  failures, and its `call_with_failover` last-resort pass retried endpoints
  that were already in active cooldown — including 429 cooldowns.
- HTTP 429 classification relied on substring matching
  (`err.to_string().contains("429")`), and `Retry-After` headers were
  ignored.

Provider free-tier capabilities existed only in
`docs/PROVIDER_RATE_LIMITS.md`, so scheduling code could not verify method
support, and unknown quota risked being treated as unlimited.

## Decision

1. **Typed capability registry** (`arb_provider::capabilities`): static,
   documented capabilities per provider, transcribed from the verified
   table in `docs/PROVIDER_RATE_LIMITS.md`. Support is tri-state
   (`Supported`/`Unsupported`/`Unknown`); WebSocket availability is never
   inferred from HTTP availability, Yellowstone gRPC is never assumed from a
   standard WebSocket, and unknown quota is distinct from unlimited. Hosts
   outside the verified table yield no record.
2. **Proactive quota manager** (`arb_provider::quota::QuotaManager`):
   integer-only token buckets per provider and per method, atomic
   reservation before sending, refund when a request is not sent, and
   conservative consumption on ambiguous outcomes (e.g. a timeout after
   send). Documented rates carry a 20% safety margin; unknown quota uses a
   conservative assumption policy (1 req/s effective) and is reported as an
   assumption. Documented per-method overrides (e.g. Helius
   `getProgramAccounts` at 5 req/s) and `"*"` wildcards (Solana public
   per-method limit) are honored.
3. **Typed transport errors** (`ProviderError::RateLimited {
   retry_after_ms }`): HTTP 429 is handled structurally with
   `http_status_as_error(false)`; `Retry-After` delta-seconds are parsed
   into the typed error. `ArbError::is_rate_limited()` replaces string
   matching at the bot RPC call sites. The display text keeps the "429"
   marker for legacy log scans.
4. **Cooldown enforcement in every failover path**: an endpoint in active
   cooldown is never retried. The last-resort pass that bypassed cooldowns
   is removed; when every endpoint is unavailable the call fails closed with
   the typed cooldown error.
5. **Quota-aware selection at the transport layer**: before every attempt,
   `call_with_failover` applies hard gates in order — endpoint cooldown,
   documented method support (`Unsupported` blocks, `Unknown` passes to the
   conservative quota path), and atomic quota reservation. Weighted rotation
   remains one input for WebSocket shard assignment and never overrides
   these hard restrictions.

## Consequences

- `PooledRpcTransport::new` keeps its signature (quota disabled);
  `new_quota_managed` enables proactive quota management. The bot's
  `build_pooled_transport` uses the quota-managed constructor.
- The scanner's `providers.rs` no longer duplicates the provider quota
  table; it reads the capability registry. `WeightedRotation` is unchanged
  and is explicitly not a quota manager.
- `ProviderError` gained a variant (shared interface change, directed by the
  Phase A directive); no exhaustive matches on `ProviderError` exist in the
  workspace.
- Jito Block Engine paths in `arb-executor` already classify 429
  structurally and keep their own `JitoRateLimiter`; they are unchanged in
  this ADR. Their raw ureq transport-error string checks remain a Phase H
  follow-up.
- Cluster compatibility is enforced at the configuration/inventory layer
  (PR #114), not in the transport; the transport is constructed per cluster.
