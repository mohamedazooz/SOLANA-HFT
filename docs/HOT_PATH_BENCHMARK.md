# Hot Path Benchmark

## Method

`#[ignore]`d test `bench_shadow_run_once`
(crates/arb-executor/src/engine.rs, `mod tests`) drives the full shadow
opportunity-to-simulation pipeline on the deterministic engine fixture:
view build (coherence + staleness), sizing search, pricing, dynamic priority +
tip repricing, seal, risk admission (now including `admit_for_execution`
capability issuance), simulation, and policy decision. No safety check is
skipped, so the numbers are an upper bound on the true per-cycle hot path
(mock simulator/transport, no network I/O).

Command:

```bash
RUSTUP_AUTO_INSTALL=0 cargo test -p arb-executor bench_shadow_run_once \
  --release -- --ignored --nocapture
```

## Baseline (before any hot-path optimization, commit with AdmittedExecution)

Environment: sandbox container, release profile, 2,000 timed iterations after
50 warm-up iterations. `std::time::Instant` per iteration.

| Metric | Value |
|---|---|
| p50 | 11,350 µs |
| p95 | 13,036 µs |
| p99 | 15,261 µs |
| max | 23,511 µs |
| mean | 11,484 µs |
| throughput | ~87 cycles/s |

## Interpretation

- This is the **baseline** for Phase 5 (measure before modifying). No
  optimization claims are made without a same-method follow-up run.
- The dominant cost is the bounded sizing search (repeated exact quote
  evaluation), not admission: the gate itself is O(accounts + ledger entries)
  integer work; the capability hash is a single sha256-style hash of the wire
  bytes (~1 KB) and is negligible relative to the 11 ms cycle.
- `AdmittedExecution` added exactly one hash of the final message at admission
  plus one re-hash + 32-byte compare immediately before signing; both are
  sub-microsecond at this message size.

## NOT VERIFIED

- Post-optimization comparison: no hot-path optimization has been applied in
  this change set, so no before/after delta is reported (reporting a delta
  without the after-run would be fabrication).
- Production-network latency (RPC/Jito RTT) is intentionally excluded here;
  end-to-end landing latency requires a live or shadow-network soak.
