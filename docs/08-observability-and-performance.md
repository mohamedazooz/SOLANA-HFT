# Observability and Performance

Trace each opportunity with correlation ID, pool IDs, account slots/provenance, active bin, traversed bins, arrays, raw inputs/outputs, fee ledger, optimizer samples, Kamino reserve/fee, final message hash, simulation units/logs, signature and realized balance deltas.

Measure provider update latency, reconnect gaps, snapshot latency, quote latency per bin, optimizer p50/p95/p99, compile/simulation latency, submission-to-landing, stale rejections and predicted-vs-realized drift.

Keep RPC, database writes, notifications and dashboard work outside the quote hot path. Use bounded channels and explicit backpressure. Never log secrets.
