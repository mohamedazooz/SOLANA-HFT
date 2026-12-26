# Scanner Reliability and Opportunity-Coverage TODO

This checklist tracks the scanner reliability work associated with PR #108.
A checked item means the code change is present in this branch; it does **not**
mean the behavior is production-proven unless the validation evidence below
also passes.

> **2026-12-24 review note** (`docs/audit/ENGINES-REVIEW-2026-12-24.md`):
> targeted scanner regressions pass (`cargo test -p bot --locked evict` →
> 3 passed; `funnel` → 1 passed), and the fmt/clippy/test/build gates below
> were verified green on the final tree (1117 tests passed). The remaining
> unchecked Validation gates (security/dependency workflows, Devnet smoke,
> review findings) and ALL opportunity-coverage items still need live/CI
> artifacts — unit tests alone do not close them, so they stay unchecked.

## Implemented in this branch

- [x] Preserve the fully-costed positive-candidate counter correction merged by PR #107.
- [x] Move exact route quote work onto bounded, persistent workers.
- [x] Carry route revisions with quote tasks and reject stale completions.
- [x] Require every successful exact quote to use a coherent HTTP snapshot strictly newer than the latest WebSocket dependency update, even when its route revision matches; slotless updates invalidate slot certainty until a later slotted update arrives.
- [x] Keep routes dirty when they are already in flight so a later fresh quote is scheduled.
- [x] Restore tasks that cannot be submitted because the bounded worker queue is full.
- [x] Convert route-evaluation panics into diagnostic failures without killing the worker.
- [x] Reuse HTTP RPC clients by endpoint and timeout.
- [x] Replace whole-cache clearing at the 32-client limit with one-entry FIFO eviction.
- [x] Replace the route-dependency cache's O(n) LRU victim scan under the quote mutex with O(1) FIFO eviction.
- [x] Add focused regression tests for both bounded cache eviction policies.
- [x] Keep fresh account bytes and same-slot snapshot validation on every quote; only dependency-key closures are cached.
- [x] Keep execution, signing, and transaction submission outside this scanner change.
- [x] Batch dynamic route, pool-universe, and retry WebSocket dependency subscriptions by shard.
- [x] Enqueue dynamic account subscriptions without blocking the scanner event loop; poll server ACKs asynchronously.
- [x] Track pending subscription keys separately from locally accepted and server-acknowledged keys; only ACK-complete shard ranges count as confirmed coverage.
- [x] Re-queue affected route quotes after an ACK to close the snapshot-to-subscription race.
- [x] Enforce the configured WebSocket account budget before issuing provider-side subscription batches.
- [x] Keep dynamic subscription requests on already-open shards; do not create a new WebSocket connection from the latency-sensitive event loop. Requests that exceed pre-opened shard capacity remain deferred and must be covered by the startup budget or a future connection manager.
- [x] Emit dirty-to-completed-quote latency samples and count refreshes exceeding the 200,000 µs target. This measures scanner quote-decision latency, not transaction submission or landing, and is not a passing latency benchmark.

## Validation gates

- [x] `cargo fmt --all -- --check` passes on the final PR head. (2026-12-24: workspace clean, exit 0)
- [x] `cargo clippy --workspace --all-targets --locked -- -D warnings` passes. (2026-12-24: clean with `RUSTFLAGS="--cfg ci"` per project CI convention — the gradual `missing_docs` set is exempted there; plain invocation still fails on that pre-existing exempted set)
- [x] `cargo test --workspace --locked` passes, including cache-eviction and nonblocking subscription-ACK tests. (2026-12-24: 1117 passed, 0 failed)
- [x] Workspace build passes. (2026-12-24: `cargo build --workspace --locked` exit 0)
- [ ] Security and dependency policy workflows pass.
- [ ] Devnet Scanner Smoke completes on the final PR head.
- [ ] The final PR head has no unresolved correctness review findings.

## Opportunity coverage and live-feed follow-up

Historical baseline from the 2026-12-16 Devnet measurement (not a current post-fix result):

- 9,127 candidate routes were reported.
- 94 routes reached exact evaluation.
- 9,033 routes remained awaiting exact quote.
- 87 of 11,691 monitored account keys were confirmed subscribed.
- No pool, BinArray, or vault notifications were observed in that run.

The following remain open until a new Devnet artifact proves otherwise:

- [ ] Re-run bounded Devnet discovery and report inventory counts by DEX and pool state.
- [x] Report route funnel counts separately: discovered, schedulable, hydrated, queued, in-flight, quoted, cost-complete, positive, rejected, deferred.
- [x] Explain every route not reaching exact quote with a stable reason code and count.
- [ ] Confirm actual pool, BinArray, TickArray, vault, and reserve subscription coverage; Clock/slot notifications alone do not satisfy this gate. Include pending/deferred keys and pre-opened-shard capacity.
- [ ] Confirm that dependency updates increment route revisions and cause fresh quotes.
- [ ] Measure queue age, queue depth, in-flight jobs, stale completions, subscription ACK delay, quote p50/p95/p99, and update-to-decision latency.
- [ ] Ensure the scanner drains or explicitly reports its remaining backlog before the measurement window ends.
- [ ] Reconcile the number of Meteora DLMM pools discovered, selected, hydrated, and quoted.
- [ ] Audit DAMM V2 discovery separately; do not infer support from DLMM counts.
- [ ] Audit DLMM active-bin traversal, required BinArray derivation, and liquidity boundaries against the pinned Meteora SDK/program source.
- [ ] Compare post-fix Devnet metrics with the historical baseline above.

## Execution and production gates (intentionally not enabled here)

- [ ] Re-quote every positive candidate from a fresh coherent account snapshot.
- [ ] Simulate the complete atomic transaction, including flash borrow and repayment.
- [ ] Verify Token-2022 transfer-fee behavior and all protocol-specific account constraints.
- [ ] Prove realized net profit after base fee, priority fee, Jito tip, DEX fees, and flash-loan fee.
- [ ] Verify transaction size, account count, compute budget, and ALT policy for each route.
- [ ] Run a controlled, explicitly approved canary only after all preceding gates pass.

## Safety boundary

This work does not enable live signing or submission and does not establish
that any measured positive quote is executable or profitable after landing.
Do not mark the remaining gates complete based only on unit tests or an
optimizer-selected positive candidate.
