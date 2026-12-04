# Pipeline Observability and Raydium Quote-Parity Hardening

Date: 2026-12-04
Status: First instrumentation slice implemented; parallel evaluation and dispatch remain gated.

## 1. Current call path

The current runtime path is:

1. Bot::run_cycle
2. WebSocket health check and optional HTTP clock/account bootstrap
3. BlockhashSource::latest_blockhash and block_height
4. AccountStore::bundle for each loop bootstrap
5. Engine::discover_keys
6. Fetch and subscribe newly discovered accounts
7. Bot::build_loop_accounts
8. Engine::run_once
9. Engine::build_view -> bounded discovery/fetch fixpoint
10. Marginal spread filter -> optimizer/quote -> Jito tip repricing
11. Risk admission (RiskGate / Executor::admit_only)
12. Flash-arbitrage instruction composition -> v1 message sealing
13. Executor::execute (simulation and policy-gated dispatch)
14. Pending submission tracking and periodic finalized reconciliation

Bot::run_cycle still evaluates configured loops sequentially. Engine::run_once still owns several stages. This change instruments those boundaries; it does not claim to have introduced parallel candidate evaluation or parallel dispatch.

## 2. Latency metrics

arb_executor::metrics::LatencyHistogram uses fixed nanosecond buckets and exports Prometheus histogram samples in seconds. Observations use atomics and fixed storage; there are no dynamic labels or per-pool metric series.

Exposed stage histograms:

- hft_rpc_bootstrap_duration_seconds
- hft_blockhash_duration_seconds
- hft_discovery_duration_seconds
- hft_account_fetch_duration_seconds
- hft_account_derivation_duration_seconds
- hft_evaluation_execution_duration_seconds
- hft_reconciliation_duration_seconds

Buckets range from 10 microseconds through 5 seconds, plus +Inf. The sum and count are exported in Prometheus seconds. Derive p50/p95/p99 from histogram buckets at query time, for example:

~~~promql
histogram_quantile(
  0.95,
  sum by (le) (rate(hft_evaluation_execution_duration_seconds_bucket[5m]))
)
~~~

Do not add pool IDs, signatures, wallet keys, or opportunity IDs as Prometheus labels. Put those high-cardinality identifiers in structured logs or traces.

This first slice does not yet export queue depth/capacity, worker occupancy, event lag, overflow counts, snapshot age, or per-stage quote sub-phases. Add those alongside the bounded worker-pool phase, not as guessed measurements.

## 3. Raydium SDK quote harness semantics

apps/bot/scripts/raydium_sdk_v2_quote.cjs previously fetched account digests before and after the SDK quote and failed if any pool/tick-array account changed between those diagnostic reads.

That was not a valid quote-consistency gate: a live CLMM pool can legitimately change while the harness is running. The quote is computed from the SDK's in-memory computePoolInfo and tickData; a later account update does not retroactively mutate those values or prove that the computed quote is invalid.

The harness now:

- records the pre/post digest-read context slots;
- records whether any diagnostic account changed during the measurement and which keys changed;
- does not fail solely because the live market moved during the measurement.

The separate compare_raydium_sdk_quotes.py remains strict:

- SDK and Rust must both return the pool;
- the pool account digest must match;
- all shared account digests must match;
- comparable quote outputs and fees must match within one raw unit;
- at least one Dynamic Fee-enabled quote must be compared.

Thus a market update is diagnostic, while a mismatch between the SDK and Rust account snapshots still rejects parity.

## 4. Important consistency limitation

The SDK harness currently loads computePoolInfo and tickData through getPoolInfoFromRpc, then separately reads account digests for cross-harness comparison. The separate digest read does not prove that every byte used internally by the SDK loader came from the same RPC context slot.

Therefore this change fixes the false failure condition but does not yet prove a single-slot immutable SDK snapshot. A stronger parity harness must decode the SDK compute structures from the exact raw account bytes whose digests are compared with Rust, or otherwise expose and verify the SDK loader's exact account payloads and context provenance.

Do not treat minContextSlot as a snapshot pin. It is a lower bound on the context at which a request may be evaluated, not a promise that multiple RPC calls return the same slot.

## 5. Safe next steps

1. Add exact raw-account provenance for the SDK CLMM pool, bitmap extension, tick arrays, mint accounts and Clock.
2. Make the SDK quote consume the decoded in-memory snapshot rather than refetching part of the working set.
3. Add a deterministic test that mutates the simulated live account store after snapshot construction and proves the quote still uses the captured bytes.
4. Split Engine::run_once into evaluation, risk admission, transaction preparation and dispatch boundaries while preserving its compatibility wrapper.
5. Add bounded parallel evaluation only after immutable snapshot, deterministic aggregation and atomic risk/capital admission are tested.
6. Add account-lock conflict scheduling from the final compiled message, including resolved address lookup tables, before parallel dispatch.

## 6. Safety gates

- WebSocket remains the ingestion path; HTTP RPC remains limited to bootstrap, recovery, blockhash, simulation and reconciliation.
- No gRPC path is introduced.
- No live submission, key handling, production configuration or Render infrastructure is changed by this instrumentation slice.
- No claim of profitable execution, Devnet landing, or end-to-end Flash Loan + Swap + Swap success is made by these tests.
