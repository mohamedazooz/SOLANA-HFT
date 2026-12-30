# Phase 2 — WS Resilience, Quote Throughput & Target-Market Coverage — 2026-12-30

Classification key (as prior readiness report): **Offline** · **Mainnet
read-only** · **Mainnet shadow** (read-only scanner, `APP_MODE=shadow`,
`CONFIG_PROFILE=shadow`, `ENABLE_LIVE_SUBMIT=false`,
`SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta`,
`SCAN_SIMULATE=0`) · **Simulated execution** (never enabled this pass).
Insufficient evidence = **NOT VERIFIED**, never PASS.

Safety: no transaction signed or submitted; simulation off in every run
(`"simulation_enabled": false` in both shadow summaries); no credentials
printed (logs URL/key-scrubbed before retention); no commit/push/merge;
pre-existing user changes preserved (see §2).

Base: `feat/track-a-hardening-and-dual-envelope` @ `3fc8d58` (verified
fresh; `.git/config` healthy, 435 bytes).

## 1. Actual changes

**F-01 — WS recovery resilience (Offline: implemented + unit fault-injection PASS; live fault path NOT VERIFIED — no disconnect occurred in either shadow window):**

1. Independent per-shard slot heads in the scanner loop: events now carry
   their source shard index; the global head is `max` over healthy shards
   only (`effective_head_slot`). One dead `slotSubscribe` stream cannot
   freeze the head while another shard advances.
2. Scoped disconnects: a single shard's `Disconnected` event degrades the
   store to per-route HTTP snapshots (`set_live_feed_active(false)`, only
   that shard's keys removed from WS-observed evidence via
   `clear_shard_observations`) instead of marking the global store
   uncertain — **only when another shard is healthy**. Total outage
   (no healthy shard, or single-feed setup) keeps the previous fail-closed
   `mark_uncertain_external` behaviour exactly.
3. Dedicated bounded recovery probe budget: `recover_account_store_watermark`
   now uses `recovery_probe_plan` — every non-cooled provider, plus at most
   ONE cooled provider (the first) per round when none are healthy. A total
   ordinary-quote cooldown no longer makes recovery fail with an empty
   reason ("…watermark: " with nothing after it, 28× in prior run1).
4. Typed, counted recovery failures: `RecoveryFailure { classes, summary }`
   with classes `transport_error`, `http_429`, `http_403`,
   `provider_cooldown`, `slot_lag`, `clock_decode_failure`, `timeout`,
   `no_available_provider`; summaries are single-line sanitized (RPC error
   text newlines previously split log lines mid-sentence — prior F-04).
5. Bounded exponential backoff + jitter (2s→4s→8s→16s→30s cap, +≤25% jitter)
   replaces the fixed synchronized 2s retry; success resets the schedule.
6. Store still never becomes healthy on an incomplete watermark: recovery
   still requires exactly one Clock account with sysvar/context/snapshot
   slot consistency and bounded head lag (`replace_from_snapshot_view_with_max_head_lag`,
   unchanged), and per-route same-provider/same-slot coherence gates are
   untouched. Recovery counters + per-shard heads are emitted in the final
   report under `account_store_recovery`.

**F-02 — snapshot/quote throughput accounting (Offline: PASS; live improvement NOT VERIFIED — see §4):**

Profile first (prior run2 evidence + source trace): coherent same-slot
snapshot fetch dominates execution (p50 0.79s); fast-reject µs samples
bimodalized the single exec sample set and drove AIMD; no per-family
emission existed. Implemented only what that evidence supports:

- Fast-rejects (worker rejected before any RPC snapshot fetch, flagged in
  `quote_workers` when the error is the WS-uncertain gate) are sampled
  separately (`fast_reject_*`), excluded from genuine percentiles **and**
  from AIMD window adaptation.
- Per-family (DEX-pair) served/in-flight + genuine p50/p95/p99 +
  fast-reject totals emitted in `quote_scheduler.per_family`.
- AIMD floor stays at worker count (`min_window`), now documented/tested.
- No snapshot-fetch batching/coherence change: multi-batch re-fetch proof
  (`coherent_view_slot`) and Clock anchoring are correctness mechanisms;
  no comparably benchmarkable change was proven safe, so none was made
  (recommendations in §11).

**F-03 — curated target-market coverage (Mainnet shadow runB: PASS for explicit per-market states):**

- New explicit mode `SCAN_CURATED_MARKETS=1`: monitored pools restricted to
  the 8 tasked pairs; mints taken from the verified `arb-pool-filter::majors`
  catalog (live-verified 2026-12-29 MPL metadata). Nothing invented.
  Note: catalog `JUP` = `JUPyiwrY…`; `J1toso1u…` is JitoSOL (a different
  mint the prior report mislabeled as JUP).
- Final report emits `curated_market_funnel`: one record per market with
  pools discovered (by DEX), routes touching the market, WS subscribed /
  first-update counts, exact-quote completion, profitability class, and a
  total typed `final_state` — no market can silently disappear.

**P3 hermeticity (in scope, fixed):** `arb-config` tests now snapshot+clear
ambient config env keys under the existing env-test lock (restored on drop).
Previously 5 tests failed under an ambient `CONFIG_PROFILE=shadow` shell;
workspace suite now passes under a hostile ambient env mix (§8).

No protocol/quote math changed. No DBC. Simulation never enabled.

## 2. Files modified

| File | Change |
|---|---|
| `apps/bot/src/scanner/scan_multi/run/config.rs` | Pure F-01 helpers: `effective_head_slot`, `disconnect_scope`, `RecoveryFailureClass` + classifier, `sanitize_recovery_error`, `recovery_backoff`, `recovery_probe_plan` + 7 tests incl. composed fault-injection scenario |
| `apps/bot/src/scanner/scan_multi/snapshot.rs` | `recover_account_store_watermark` rewrite: probe plan bypassing ordinary cooldown (bounded), typed `RecoveryFailure`, single-line summaries |
| `apps/bot/src/scanner/scan_multi/run/entry.rs` | Per-shard events/heads; scoped disconnect handling; backoff+jitter recovery scheduling + typed counters; classified scheduler completions; curated-mode pool restriction; final-report `account_store_recovery` + `curated_market_funnel` |
| `apps/bot/src/scanner/scan_multi/run/ws.rs` | `clear_shard_observations` (per-shard evidence clearing) |
| `apps/bot/src/scanner/scan_multi/run/scheduler.rs` | Fast-reject/genuine sample split, AIMD excludes fast-rejects, per-family samples + summary emission, split test |
| `apps/bot/src/scanner/scan_multi/run/quote_workers.rs` | `fast_reject` flag on results (WS-uncertain pre-RPC rejections) |
| `apps/bot/src/scanner/scan_multi/curated.rs` (new) | 8-market registry (verified majors mints), total typed funnel classifier, curated pool filter + tests |
| `apps/bot/src/scanner/scan_multi/mod.rs`, `run/mod.rs` | Module/import wiring |
| `crates/arb-config/src/lib.rs` | Hermetic env-test guard (snapshot/clear/restore ambient keys) |
| `.env.example`, `CHANGELOG.md` | `SCAN_CURATED_MARKETS` documented; Phase-2 entry |

Pre-existing user change preserved untouched throughout:
`M docs/reports/METEORA-INVENT-DEEP-AUDIT.md` (not edited this pass).
New artifacts: this report + `artifacts/phase2-20261230/`.

## 3. Root cause per P1

**F-01 (P1, prior run1):** any shard's `FeedEvent::Disconnected` called
`mark_uncertain_external` globally (entry.rs, pre-fix), clearing *all*
WS-observed evidence; every quote then fail-closed rejected ("RPC recovery
is required") — 86/97 evaluations. Recovery required a non-cooled provider
(`snapshot.rs` cooldown filter) with a fixed 2s retry; all-cooled produced
an empty failure string; RPC error newlines mangled logs. One shard's
stream end = total quote outage. *Fix:* §1 items 1–5. Same-slot coherence
and fail-closed total-outage behaviour preserved.

**F-02 (P1, prior run2):** coherent snapshot fetch (seconds) dominates;
exec samples conflated µs fast-rejects with genuine RPC-bound quotes, so
AIMD adapted on the wrong population (window 8→15 in fault run, 8→5 in
healthy run); no per-family/per-outcome emission to target optimization.
*Fix:* §1 F-02 items. Live throughput effect **NOT VERIFIED** (§4) —
provider latency variance between windows swamps the accounting change,
which by design does not alter dispatch volume in healthy windows
(fast_reject_total = 0 in both Phase-2 runs).

**F-03 (P1):** universe was a local targeted inventory + WSOL graph with no
per-pair funnel; five tasked markets never reached exact quote and the
report could not say why. *Fix:* curated mode + total funnel (§6).

## 4. Before/after benchmark table

Identical settings: targeted inventory, `--watch-seconds 120`, drain cap
45s, simulation off. Prior = readiness run2 (healthy WS). Phase-2 runA =
this pass. **Provider/network conditions differ between windows; treat
latency rows as confounded — no improvement is claimed.**

| Metric | Prior run2 (baseline) | Phase-2 runA | Verdict |
|---|---|---|---|
| Candidate routes | 141 | 138 | comparable inventory ✓ |
| Exact evaluations (unique routes w/ classification) | 19 | 2 (17 reevaluations) | **worse this window — NOT VERIFIED as code effect** |
| Stale results discarded | 79 / 120 dispatched (66%) | 39 / 59 dispatched (66%) | ratio unchanged |
| Exec p50 / p95 (genuine, now split) | 0.79s / 3.65s (mixed samples) | 1.45s / 17.7s (genuine only) | worse; provider latency dominated this window |
| Fast-reject samples | conflated (run1 p50 44µs) | separated; total 0 this window | accounting PASS (Offline + emission) |
| Scheduler wait p50 / p95 | 204µs / 6.49s | 45µs / 7.19s | comparable |
| AIMD window end | 5 | 4 (= worker-count floor) | floor holds |
| Per-family percentiles | NOT VERIFIED (absent) | emitted (§7) | PASS |
| Positive routes | 0 | 0 | gross-negative throughout |

Offline synthetic scheduler benchmark (100–5,000 routes, existing test)
passes unchanged. A comparably-instrumented same-window A/B was not
possible without re-running the baseline binary; labelled **NOT VERIFIED**
rather than claimed.

## 5. Fault-injection results

Offline deterministic tests (all PASS): per-shard head survival with dead
shard 0; disconnect scope (degrade vs uncertain at every healthy-count);
all-cooled recovery probe plan (exactly 1 probe, 2 skipped); timeout
classification overriding payload text; 429/403/lag/clock-decode classes
with distinct counter slots; backoff bounds (2s base, 30s cap, jitter
clamped); single-line sanitization; composed scenario
`fault_injection_scenario_dead_shard_cooldown_timeout_then_restore`
(dead shard → healthy head advances → all cooled → 1 probe → timeout →
bounded backoff → restore → head resumes, no incomplete watermark).
Incomplete-watermark rejection itself is covered by pre-existing
`arb-state`/`snapshot.rs` recovery-anchor tests (unchanged, passing).

Live: neither shadow window had a disconnect or recovery attempt
(runB report: attempts=0, shard_healthy=[true,true]), so the live
kill-one-stream → restore sequence is **NOT VERIFIED** this pass. Recovery
latency/failure-class counters are emitted and were all zero, as expected
in healthy windows.

## 6. Per-market coverage table (Mainnet shadow, runB curated, 120s+45s)

Curated restriction: 121 pools from 9,307 targeted-inventory pools.
Every market reached an explicit state; none silently disappeared.

| Market | Pools discovered | Routes | WS subscribed | First update | Exact quote | Final state |
|---|---|---|---|---|---|---|
| SOL/USDC | 49 | 11 | 7 | 2 | **yes** | `gross_unprofitable` |
| SOL/USDT | 11 | 16 | 7 | 3 | **yes** | `gross_unprofitable` |
| JUP/SOL | 20 | 9 | 7 | 4 | no | `scheduled_not_yet_evaluated` (deferred: dispatch window) |
| WBTC/SOL | 19 | 13 | 7 | 2 | no | `scheduled_not_yet_evaluated` |
| ZEC/SOL | 11 | 1 | 2 | 1 | no | `scheduled_not_yet_evaluated` |
| ANT/USDC | 0 | 0 | 0 | 0 | no | `no_supported_pool_discovered` |
| NVDAx/SOL | 0 | 0 | 0 | 0 | no | `no_supported_pool_discovered` |
| WSOL/PUMP | 11 | 5 | 5 | 1 | no | `scheduled_not_yet_evaluated` |

ANT/USDC and NVDAx/SOL have no pool in the targeted local inventory at
all — an explicit, measurable `no_supported_pool_discovered`, not a
silent drop. (Whether live pools exist outside this inventory file is
**NOT VERIFIED** — full on-chain discovery was not run.)

## 7. Per-DEX latency table (Mainnet shadow, runA genuine exec samples)

| Family | Served | Exec p50 | Exec p95 |
|---|---|---|---|
| DAMM-V2→DAMM-V2 | 7 | 0.48s | 1.38s |
| DAMM-V2→Meteora-DLMM | 7 | 0.66s | 1.15s |
| DAMM-V2→Raydium-CLMM | 5 | 2.32s | 2.47s |
| Meteora-DLMM→DAMM-V2 | 7 | 2.95s | 5.10s |
| Meteora-DLMM→Meteora-DLMM | 4 | 1.63s | 2.14s |
| Meteora-DLMM→Raydium-CLMM | 7 | 1.77s | 17.7s |
| Raydium-CLMM→DAMM-V2 | 7 | 1.55s | 2.37s |
| Raydium-CLMM→Meteora-DLMM | 5 | 4.27s | 22.6s |
| Raydium-CLMM→Raydium-AMMv4 | 8 | 1.93s | 3.53s |
| Raydium-CLMM→Raydium-CLMM | 2 | 0.77s | 0.77s |

Fast-reject totals 0 in both runs (healthy windows). Worker utilization is
still not directly emitted (jobs started/completed exist in-process) —
unchanged **NOT VERIFIED** item from the prior report.

## 8. Test results

Exact commands (safety env forced; workspace suite additionally run under
a deliberately hostile ambient env):

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | exit 0 |
| `cargo test -p bot --offline` (scan_multi bin) | 310 passed, 0 failed |
| New-test selection (recovery/disconnect/per-shard/fast-reject/curated/funnel) | 16 passed |
| `cargo test -p arb-config --offline` under `APP_MODE=production CONFIG_PROFILE=shadow ENABLE_LIVE_SUBMIT=true SIGNER_BACKEND=file` | 48 passed (previously 5 failures) |
| `cargo clippy --workspace --all-targets -- -D warnings` | exit 0 |
| `cargo test --workspace --offline` under full shadow env | **1,518 passed, 0 failed** (baseline 1,507 + 11 new) |
| `cargo build --release -p bot --bin scan_multi` | exit 0 (3m36s) |
| runA / runB shadow (120s watch + 45s drain cap) | exit 0 both; `simulation_enabled:false`; 0 positive routes; lifecycle invariant holds |

No test was deleted, skipped, or weakened. The hermeticity fix changes
test scaffolding only (guard clears/restores ambient keys); production
config resolution is untouched.

## 9. Remaining NOT VERIFIED

Carried from prior report, unchanged: DLMM-Pro deployed program version /
live quote; Tx-v1 builder + mainnet `simulateTransaction` on a real
positive route (none exists); Token-2022 fee-bearing mint end-to-end live;
LaserStream (not integrated); Kamino `flash_loan_fee_sf` Dec-29 vs Dec-30
discrepancy. New/updated: live F-01 kill-stream→restore sequence (no
disconnect occurred); F-02 live throughput improvement (confounded
windows, §4); worker utilization %; ANT/NVDAx live pool existence outside
the targeted inventory file; snapshot-fetch stage-by-stage latency split
(snapshot vs clock vs decode vs quote-internal breakdown still aggregated
inside worker execution time).

## 10. Risks/limitations

- Scoped disconnect relies on `feed.is_healthy()` at event-processing
  time; a feed mid-reconnect may briefly report healthy with a gap —
  mitigated because routes still require fresh same-slot HTTP snapshots
  on the degraded path and bundle_live stays disabled while any shard is
  unhealthy.
- Recovery cooldown-bypass probes are bounded (≤1 cooled provider/round,
  backoff schedule) but do add traffic a fully-cooled provider would
  otherwise not receive; the probe is a single Clock account read.
- Shard-1 head read 0 in runB (no slot/account events routed there that
  window) — per-shard accounting is honest, but subscription distribution
  meant one shard carried the observed head.
- F-02 accounting changes do not reduce RPC round trips; genuine-quote
  latency remains provider-bound (seconds), still ≫ freshness horizon.
- Curated mode depends on the targeted inventory file; absent pairs
  (ANT/NVDAx) may reflect inventory age, not market absence.

## 11. Next-phase recommendation

1. **Live F-01 fault injection** (needs explicit approval for a targeted
   experiment window): kill one shard's slotSubscribe in shadow, assert
   healthy-shard quoting continues and recovery counters/latency behave.
2. **F-02 profiling instrumentation**: split worker execution into
   snapshot-fetch / decode / optimizer stages (counters exist per-stage
   latencies only in aggregate today), then A/B snapshot batching or
   Clock-pin reuse under identical windows before changing coherence code.
3. **Curated inventory refresh**: run full on-chain discovery once to
   resolve ANT/USDC + NVDAx/SOL existence; consider promoting
   `scheduled_not_yet_evaluated` markets by dispatch priority.
4. Simulation-on stage remains blocked on a verifiable positive route —
   none found in 22 (prior) + 6 (this pass) exact evaluations; best gross
   remains negative before external costs. DBC remains deferred.

*Evidence: `artifacts/phase2-20261230/` (`runA-targeted.log`,
`runB-curated.log`, `runB-report.json`, `workspace-test-shadow-env.log`;
URLs/keys scrubbed). No commit/push performed.*
