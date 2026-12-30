# Mainnet Shadow Readiness & Coverage Validation — 2026-12-30

**Classification key (used for every result below):** `Offline` (local tests/fixtures) ·
`Mainnet read-only` (RPC/HTTP/WS reads, exact quotes from live snapshots) ·
`Mainnet shadow` (the read-only scanner running against mainnet-beta with
`APP_MODE=shadow`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`,
`SCAN_SIMULATE=0`) · `Simulated execution` (only if a run explicitly enables the
read-only `simulateTransaction` path — **no run in this pass did**).
Insufficient evidence is labelled **NOT VERIFIED**, never PASS.

**Safety evidence for both runs:** process env forced
`APP_MODE=shadow CONFIG_PROFILE=shadow ENABLE_LIVE_SUBMIT=false
SIGNER_BACKEND=disabled SOLANA_CLUSTER=mainnet-beta SCAN_SIMULATE=0` before
launch; the scanner's `.env` loader never overrides pre-set process env
(`apps/bot/src/scanner/scan_multi/env.rs:139` skips keys already present) and
blocks wallet/secret keys from `.env` import (`env.rs:100-120`).
`scan_multi` contains no signing/submission code path
(`apps/bot/src/scanner/scan_multi/mod.rs:8` — "This tool never submits
transactions"; simulation emits `"transaction_submitted": false`,
`simulation.rs:655`). Executor policy independently hard-refuses mainnet live
submission (`crates/arb-executor/src/lib.rs:794-796`,
`MAINNET_LIVE_EXECUTION_DISABLED`) and the kill switch is checked before any
transport call (`lib.rs:1483` test `kill_switch_blocks_before_any_transport_call`,
passing). **No transaction was signed or submitted; no credential was printed**
(run logs were URL-redacted before retention, see §4).

---

## 1. Executive Summary

- **Two bounded Mainnet shadow runs executed** (read-only exact quotes,
  simulation OFF): run1 = 150 s watch + 60 s drain (exit 0, 261 s wall);
  run2 = 120 s watch + 45 s drain (exit 0, 211 s wall). Evidence:
  `artifacts/shadow-readiness-20261230/run{1,2}.utf8.log` (URL-redacted).
- **Run1 (WS fault):** one WebSocket shard's `slotSubscribe` stream ended;
  the store went uncertain and **86 of 97 route evaluations were rejected
  fail-closed** ("live account state is uncertain … RPC recovery is
  required"). HTTP watermark recovery failed 28 times and succeeded once.
  Only 3 exact evaluations completed, all gross-negative.
- **Run2 (healthy WS):** 19 exact evaluations with full fee snapshots, **all
  gross-negative before external costs** (best −275 lamports at the minimum
  0.001 SOL loan). 22 further routes were rejected by the marginal-spread
  pre-filter before sizing. **Zero verifiable net-positive opportunities.**
- **Offline verification is green:** `cargo fmt --all -- --check` clean;
  `cargo test --workspace` **1507 passed / 0 failed** (clean-env rerun, §12);
  `cargo clippy --workspace --all-targets -- -D warnings` clean.
- **No code was changed.** Every candidate defect found is documented with a
  proposed fix instead (§15); the two proven defects are observability-grade
  (recovery-failure log mangling, §9/§10) and the substantive resiliency and
  throughput issues need design decisions, not speculative patches.
- **Verdict:** ready to *continue* read-only Mainnet shadow; **not ready** for
  a simulation-on stage (Phase "next stage") until the P1 items in §15 are
  addressed. DBC: **defer** (§11 of the tasking; §14 here).

## 2. Repository Integrity

Verified fresh at task start (not inherited from any prior report):

| Check | Observed |
|---|---|
| Branch / HEAD | `feat/track-a-hardening-and-dual-envelope` @ `3fc8d58` ("feat: Track A P0+P1 hardening, tip-free fallback envelope, and unified allowlists (ADR 0008)") |
| `.git/config` | Healthy, 435 bytes, valid remote `https://github.com/mohamedazooz/SOLANA-HFT.git`. **Contradicts** the prior report's "corrupted config" claim (`docs/reports/METEORA-INVENT-DEEP-AUDIT.md` §D8 describes a 10,648-byte all-zero config) — that state no longer exists; no repair was performed or needed. |
| Working tree | Exactly one pre-existing user modification, preserved untouched throughout: `M docs/reports/METEORA-INVENT-DEEP-AUDIT.md`. This pass added only `artifacts/shadow-readiness-20261230/` (evidence) and this report. |
| Safety env in `.env` (names/emptiness only, values never printed) | `RPC_HTTP_URL` and `WS_URL` non-empty; `APP_MODE` (len 6), `ENABLE_LIVE_SUBMIT` (len 5), `SIGNER_BACKEND` (len 8) set; cluster set. Process env overrode all of them for the runs regardless. |
| Toolchain/deps | Pinned DLMM `commons` rev `1532e540…` (`crates/arb-meteora-dlmm/Cargo.toml`, workspace-inherited); release binary rebuilt from HEAD before the runs (`cargo build --release -p bot --bin scan_multi`, 4m14s, exit 0) — the pre-existing Dec-29 binary was **not** trusted. |

No commit, push, merge, reset, or clean was performed. `git status` at the end
shows only the pre-existing `M` above plus the new untracked evidence/report
paths.

## 3. Architecture Findings

Data path traced end-to-end (pool-discovery → exact quote → route evaluation),
with counters verified at their emission sites, not by metric name:

| Stage | Input → Output | Latency (measured, run2 unless noted) | Failure modes (observed) | Retry / staleness / backpressure |
|---|---|---|---|---|
| Inventory (targeted local file) | 10,657 discovered pools → 9,307 monitored → 139–141 WSOL-rooted candidate routes | inventory discovery 20.0 s (run1) | `hygiene_mint_rejected` 1,350 pools (explained, §5) | Rescan 60 s; local inventory, not live GPA walk |
| HTTP warmup | 3 providers `getSlot`-class probe → all `ready` | 1,384 / 1,514 / 1,583 ms | none in either run | — |
| WS subscription | 201–238 intent accounts, budget 800, 2 shards (Helius main + Z2) | confirm wait ≤60 s cap | run1: slotSubscribe stream end on feed-1; 56 dependency-endpoint connect timeouts (10 s each); run2: none | ACKs ≠ observations; health diagnosis state machine (Pending/Confirmed/Healthy) at `run/config.rs:229-310` |
| Hot-gate precheck (`arb-pool-filter` bridge, `filter_gate.rs`) | dirty route → pass/skip on cached WS state | — | run1: 395 passed / 1,688 skipped (stale/silence/skew) | Re-dirtied on next WS update; never quotes from missing data |
| Bounded priority scheduler (`run/scheduler.rs`) | admission → dispatch (tier, rank bucket, per-family cap 4, AIMD window) | run2: wait p50 204 µs / p95 6.5 s; run1 (fault): p50 95.8 s | TTL expiry (180 s configured) never hit; obsolete pops 150 (run1) / 811 (run2) — revision churn, handled | Bounded capacity 256, coalescing per route, lazy stale-heap discard; in-flight freed on completion/stall-recovery |
| Quote workers (bounded channels, panic-caught, `run/quote_workers.rs`) | dispatched task → exact-quote evaluation JSON | exec p50 0.79 s / p95 3.65 s / p99 5.4 s (run2) — verified at source: `duration_us` spans `evaluate_candidate` (`quote_workers.rs:130-176`) | worker panic → synthesized `worker_panic` rejection, route not stranded; WS-uncertain fast-reject (µs) bimodalizes run1 exec p50 (44 µs) | Bounded job+result channels (256); results harvested every loop turn; stall watchdog (`quote_inflight_stall_ms`, 120 s) re-dirties |
| Coherent HTTP snapshot (`snapshot.rs`) | route keys → same-provider/same-slot view (Clock-anchored, `min_context_slot`) | dominates exec time | run1: 5 coherent-snapshot failures rejected fail-closed; Clock "error sending request" during recovery storm | 2 attempts/provider-set; provider cooldowns on failure |
| Route evaluation (`evaluation.rs`) | snapshot → marginal-spread filter → exact multi-hop sizing → fee waterfall | included above | marginal reject (22, run2) / no-positive-size (19+3) | Fail-closed on any incompleteness; route invalidated on newer WS update |

**Counter trust check:** scheduler `execution_p50_us=44` in run1 initially
looked like a metrics bug. Source inspection proves it is real: most run1 jobs
were WS-uncertain fast-rejects returning in microseconds, while genuine quotes
p95 at 1.87 s (`quote_duration_p95_us`). The two distributions are conflated
in one sample set — a reporting wart (P3, §15), not a counter bug.

## 4. Mainnet Discovery Results

*Label: Mainnet shadow (read-only quotes; simulation disabled).*

| Signal | Run1 (150 s + 60 s drain) | Run2 (120 s + 45 s drain) |
|---|---|---|
| HTTP warmup | 3/3 ready (1.38–1.58 s) | ready (no warmup failures logged) |
| WS shards | 2 connected; feed-1 `slotSubscribe stream ended` → disconnects=2 | 2 shards, healthy=2→3, no disconnects |
| WS notifications | 556 (then frozen; head slot stuck at 487,756,264 across all 4 heartbeats) | 731 → 1,315 → 1,701; head slot advancing |
| Subscription ACKs / timeouts / failures | 364 / 1 / 1; health `awaiting_subscription_acks` at end | 557 requests accepted; health `healthy` |
| Dependency connections | 56 accounts skipped, each after 10 s timeouts across all endpoints | 0 skipped |
| Store uncertainty | 86/97 evals rejected "RPC recovery required"; watermark recovery failed 28×, succeeded 1× | never uncertain; recovery never needed |
| Exact evaluations | 3 (all before the fault, offsets +6–13 s) | 19 with fee snapshots (+22 marginal rejects) |
| Exit / in-flight at shutdown | 0 / 0 routes, lifecycle invariant holds | 0 / 0 routes, invariant holds |
| Simulation | disabled (`"simulation_enabled": false`) | disabled |

HTTP-first-then-WS ordering works (warmup ready → shards connect → ACKs →
notifications flow in run2). Reconnect accounting exists and fired in run1
(reconnects=2) but did **not** restore a quoteable store within the window —
the recovery path is the weak link (§9). Duplicate suppression is by
construction (route revisions + coalescing; `coalesced_dirty_marks` 1,723 in
run1) and showed no double-submission (`positive_selected_route_duplicates=0`;
no positives existed to duplicate). Helius LaserStream: **not integrated** in
this path (feeds are Helius JSON-RPC WSS main + Z2); no LaserStream claim made.
Rate-limit behaviour: no 429/403 rejection class appeared in either run's
reasons; provider cooldowns engaged on transport errors (see §9).

## 5. Pool Quality & Coverage

The scanner does **not** use a curated pair list. With
`SCAN_INVENTORY_MODE=targeted` it loads a *local* inventory
(`source: "targeted-local-inventory"`, `complete: false`,
`full_live_program_discovery_performed: false`), monitors 9,307 pools
(DLMM 4,999; DAMM-V2 3,000; CLMM 2,000; CPMM 656; AMMv4 2), drops 1,350 as
`hygiene_mint_rejected` (dormant-by-reason — an explicit, measurable bucket,
not a silent drop), and builds 139–141 WSOL-rooted candidate routes.

Buckets as implemented (`arb-pool-filter` `RejectReason`, `types.rs:20-50+`;
`PoolLifecycle`, `types.rs:179-190`; static gate before the hot gate):
Eligible = passes static (mint allowlist/Token-2022 safety/curve/reserve) +
hot gate (slot lag ≤10, leg skew ≤10, WS silence ≤5 s — deliberately looser
than HFT defaults, `filter_gate.rs:44-60`); Watchlist/Deferred = dormant or
awaiting-validation pools (139–141 routes sat in `deferred` at both run ends —
pending, re-dirtied on update, **not** rejected for missing data); Rejected =
typed `RejectReason` with counters at source. "Unsupported" (e.g. hygiene mint
reject, Token-2022 hook) is distinguished from "data not arrived"
(deferred/awaiting). This satisfies the Phase-3 requirement structurally.

**Coverage gap vs the tasked target markets:** exact quotes were produced for
only six intermediate mints — USDC (`EPjFWdd5…`), JUP (`J1toso1u…`), PUMP
(`C5xph2yL…pump`, i.e. WSOL/PUMP was reached), and three others
(`he1iusmf…`, `4k3Dyjzv…`, `27G8MtK7…`). **SOL/USDT, WBTC/SOL, ZEC/SOL,
ANT/USDC and NVDAx/SOL never reached an exact quote** in either run — whether
their routes exist in the 141 or were starved by the scheduler/WS faults is
**NOT VERIFIED** (no per-pair funnel emission). Pool *count* (9,307) is
explicitly not a quality signal here; exact-quote coverage is 19/141 routes.

## 6. Meteora Adapter Validation

*Label: Offline (pinned-source + fixture parity) and Mainnet read-only (quotes
against live snapshots in §4 runs). No protocol math was changed.*

| Adapter | Program / pin | Evidence | Verdict |
|---|---|---|---|
| `arb-meteora-dlmm` (`lb_clmm`) | `LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo`; commons rev `1532e540…` | Owner+discriminator decode, `commons::quote_exact_in`, full-consumption gate (`amount_left==0`, KB README §Exact-in), prefix search that independently reproduces the fill; 76 tests incl. SDK-historical mainnet-byte vectors (`tests/sdk_historical_vector.rs`) and golden fixtures. Live: DLMM legs quoted in runs (e.g. SOL→JUP fee_raw=90/protocol=10 at 1,000,000 in). | PASS (Offline + Mainnet read-only quotes). One known upstream attribution delta (`split_fee` LO gating, fee-split only, amount-out unaffected) documented in the prior deep audit §D1 — pin-bump is a separate reviewed task, not done here. |
| `arb-meteora-dlmm-pro` | `dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n` (`lib.rs:65`); port of pinned `dlmm-pro-sdk@908b1d8` commons | 17-account swap incl. `pool_authority` idx 1 matches program-0.2.0 IDL; `amount_left>0` and whole-input-transfer-fee reject; 18 tests. **No DLMM-Pro pool was exact-quoted in either shadow run** (not in the 141 routes' evaluated set); deployed mainnet program version **NOT VERIFIED** from chain in this pass. | PARTIAL — Offline PASS; Mainnet read-only **NOT VERIFIED** |
| `arb-damm-v2` (`cp-amm`) | `cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG` (`lib.rs:56`); targets program 0.2.6 | RateLimiter→flat-cliff semantics (0.2.6), `swap2` 14 accounts; 76 tests. Live DAMM-V2 legs quoted (fee_raw=2,429/protocol=607 in run1 sample). Differential vs Invent's older 0.2.5 pin documented previously — SOLANA-HFT is ahead; no port. | PASS (Offline + Mainnet read-only) |
| `arb-meteora-damm-v1` | `Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB` (config const) | CP-only; **Stable-curve and non-zero partner-fee pools reject fail-closed** (`lib.rs:556-562`), classic SPL only, min-fee-1; 12 tests incl. `stable_and_partner_fee_pools_reject_fail_closed`. No DAMM-V1 pool appears in the shadow inventory/routes. | PASS fail-closed (Offline); coverage gap P2 (§15) |

Token-2022: DLMM/Raydium paths subtract input/output transfer fees from mint
state with fail-closed unknown-extension handling (`arb-raydium` KB-confirmed);
all transfer-fee fields were 0 in the 22 exact evaluations (mints involved
carry none) — **NOT VERIFIED** against a fee-bearing mint in this pass.

## 7. Quote Accuracy

- **Offline:** targeted suites pass (`arb-meteora-dlmm`, `-dlmm-pro`,
  `arb-damm-v2`, `arb-meteora-damm-v1`, `arb-tx`, `arb-kamino-klend` — exit 0,
  §12). DLMM parity is against the pinned `commons` itself plus saved
  mainnet-byte SDK vectors; Raydium against pinned program sources (KB
  authority order). This is differential coverage where a reference exists.
- **Mainnet read-only:** every exact quote consumed a same-provider,
  same-slot coherent snapshot (Clock-anchored; incomplete snapshots rejected —
  5 in run1, fail-closed). Stale results discarded at harvest: 20 (run1) /
  79 (run2) — the revision/slot guard works, at a real throughput cost (§10).
- **Edge cases:** partial-fill rejection, bin-array cap rejection, overflow via
  checked math — covered by fixture tests, not by mainnet occurrences in this
  pass. Price-impact fields present per hop (e.g. 12 bps in run1 sample).
- **NOT VERIFIED:** a fee-bearing Token-2022 route end-to-end on mainnet;
  DLMM-Pro live quote parity; any quote-vs-on-chain-simulation comparison
  (simulation deliberately off).

## 8. Route Composition

Code-verified hard constraints (`crates/arb-tx/src/lib.rs`): Transaction v1
only (`VersionedMessageV1::V1`), **no ComputeBudget instructions** (rejected,
`lib.rs:345`), ≤64 inline addresses (`TX_V1_MAX_ADDRESSES`, `lib.rs:69`),
≤4,096-byte sealed envelope (`lib.rs:309`, test `message_cap_above_4096…`),
CU limit ≤1,400,000 (`MAX_COMPUTE_UNIT_LIMIT`, `lib.rs:76`), loaded-accounts
data ≤64 MiB (`lib.rs:79`, range-checked `lib.rs:541-544`), fee snapshot
validated against the sealed message (`validate_fee_snapshot`, `lib.rs:226`;
`SignerPolicy::validate` re-checks signature count, CU limit presence,
loaded-limit, per-instruction account/data equality). No ALT/V0 code path
exists in the builder. Route graph: cycles rooted at the loan mint
(WSOL loan mint, 1:1 SOL, per `scanner_started.base_currency_mode`), hops
2..=6 (`MAX_ROUTE_HOPS=6`, `arb-strategy/src/graph/topology.rs:10`), atomic
single-transaction composition with token-flow continuity audit
(`arb-tx/src/lib.rs:1005`). Observed routes: 2-hop cycles only (all 22 exact
evals), required-account counts 5–10 per hop — far inside limits.

**NOT VERIFIED:** a mainnet route actually passing through the v1 builder +
`simulateTransaction` (no positive route ever reached that stage; simulation
was off). Criterion 8 in §12 is therefore split Offline PASS / Mainnet
NOT VERIFIED. A positive quote alone is never labelled executable in the
scanner output (`positive_requires_simulation` funnel stage exists and stayed
0).

## 9. Fee Snapshot Audit

Per-component provenance in the sealed snapshot (run2 samples):

| Component | Value (run2 examples) | Source (as labelled in snapshot) | Fresh/stale handling |
|---|---|---|---|
| Base fee | 5,000 lamports ×1 signature | protocol constant via `signature_count=1` (no per-value slot/source field — P3 gap) | `base_fee_defaulted=false` flag |
| Priority fee | 25,000 (fallback) / 100,000 (live) | `rpc-route-writable-no-cache-background-refresh` (fallback=true) / `v1-sample-converted-helius-priority-fee-api-veryHigh-cached-fresh` / `…-stale-cache…` (priority_stale=true) | fallback/stale flags carried; V1 absolute-lamports semantics (never re-multiplied by CU) |
| Jito tip | 0 | `jito-bundle-disabled` (`bundle_enabled=false`) | Shadow guard: tip modelled only when bundle submission is authorized (Part-1 fix, still in place); never repriced after sizing without recomputation — no positive ever reached repricing in these runs |
| Kamino flash fee | fee_sf 11,529,215,046,068 (≈0.001%) → 10 raw at 1,000,000 loan | reserve state from the same coherent snapshot; `effective = max(on-chain, MIN_FLASH_LOAN_FEE_SF)` with explicit `flash_loan_fee_source` in the full evaluation (`evaluation.rs:889-896,1952-1957`) | mismatch vs adapter fraction = hard reject (`evaluation.rs:897-903`) |
| DEX fees | inside `amount_out`; per-hop `fee_raw`/`protocol_fee_raw`/`creator_fee_raw` emitted | pool state in snapshot | protocol fee is a subset (reporting), never double-subtracted |
| Token-2022 transfer fees | 0 in all 22 evals | mint state | fail-closed when unknown |
| ATA rent | `ata_rent_deducted_from_route_profit=false` on every eval | separate inventory accounting (`arb-tx/src/ata_inventory.rs`) | existing ATA ≠ per-trade charge; rent kept out of trade SOL |

Findings:
1. **Kamino fee_sf discrepancy (P3, NOT VERIFIED root cause):** the Dec-29
   Part-1 report measured on-chain `flash_loan_fee_sf=0` on three reserves;
   both Dec-30 runs read `reserve_flash_loan_fee_sf = effective =
   11,529,215,046,068`, exactly the `.env` floor value — and the code reads
   that field raw from decoded reserve state (`evaluation.rs:889`, adapter
   decode does not apply the floor, `arb-kamino-klend/src/lib.rs:127-152`).
   Either governance set 0.001% overnight, a different reserve was read, or
   the Dec-29 probe differed. The floor is conservative either way (never
   understates the fee), but the discrepancy needs a fresh read-only reserve
   probe to disposition. The condensed `route_reevaluated` event also drops
   `flash_loan_fee_source`, so the log alone cannot distinguish live-vs-floor.
2. **Priority-fee fallback snapshots still cost a route** (run1: all 3 evals
   `priority_fallback=true` at the 25,000 default). Flags make this auditable;
   no positive was ever admitted on a fallback snapshot in evidence, and the
   `costs_complete` gate exists upstream — but a positive-on-fallback case is
   **NOT VERIFIED** absent.
3. Snapshot carries `observation_timestamp_ms`, per-component source strings
   and stale/fallback flags, plus `quote_slot`/`slot` per evaluation — close
   to, but not fully, "source+time+slot per value" (base fee and Kamino fee
   lack their own slot field in the condensed event).

## 10. Scheduler Throughput

*Label: Mainnet shadow measurements; unmeasured items marked NOT VERIFIED.*

| Metric | Run1 (WS fault) | Run2 (healthy) |
|---|---|---|
| Scheduler wait p50 / p95 / p99 | 95.8 s / 100.8 s / 100.8 s | 204 µs / 6.49 s / 6.50 s |
| Channel queue wait p50 / p95 | 45 µs / 0.95 s (p99 8.69 s) | p95 4.30 s |
| Quote execution p50 / p95 / p99 | 44 µs / 2.20 s / 10.18 s (bimodal: fast-rejects + real quotes) | 0.79 s / 3.65 s / 5.44 s |
| `quote_duration_p95_us` | 1.87 s | 1.68 s |
| Dispatched / coalesced / obsolete / expired / full | 117 / 128 / 150 / 0 / 0 | 120 / 215 / 811 / 0 / 0 |
| Stale results discarded | 20 | 79 |
| AIMD window | 8 → 15 | 8 → **5** (shrunk toward min=4 under slow executions) |
| Per-DEX throughput | **NOT VERIFIED** (no per-family emission in summary) | **NOT VERIFIED** |
| Worker utilization | **NOT VERIFIED** directly (jobs_started/completed exist in-process; not in final summary) | **NOT VERIFIED** |
| Discovery→quote / WS-update→quote latency | dirty→refresh p95 100.9 s (fault-dominated) | **NOT VERIFIED** as a clean percentile |

Failure-class tests from code (not injected this pass): queue saturation →
bounded `Full` outcome + requeue preserving enqueue time
(`scheduler.rs:443-478`); provider cooldown filtering
(`snapshot.rs:356`); WS disconnect → store uncertain → fail-closed +
watermark recovery attempt every ≥2 s (`entry.rs:2115-2152`); slow worker →
stall watchdog re-dirties and frees the slot (`entry.rs:1292-1310`, unchanged
behaviour proven in run1: `in_flight=0` at shutdown, 0 stalled recoveries
needed); worker panic → caught, synthesized rejection
(`quote_workers.rs:140-176`); queue expiry → TTL pop + re-dirty (never fired:
TTL 180 s > drain windows); duplicate candidate → coalescing (≤1 pending per
route). **in_flight leak: none observed in either run** (invariant holds,
pending=0, in_flight=0 at exit).

Root-cause assessment for run1's 95 s scheduler wait: **not a scheduler bug.**
Run2's p50 is 204 µs with the same scheduler. In run1, tasks queued behind
(a) the WS-uncertainty gate (workers fast-rejected but dispatch/harvest still
cycled through 117 jobs), (b) 56 × 10 s dependency-connect timeouts during
setup, and (c) an AIMD window that can only grow by +1 per `window` fast
completions (`scheduler.rs:500-510`) — from 8 it reached only 15 by run end,
and *shrank* to 5 in run2 under legitimately slow (seconds-scale) coherent
snapshot fetches. The window adaptation treats provider latency as congestion
and throttles dispatch accordingly; with exec p50 ≈0.8 s the quote pipeline
sustains ~1–5 routes/s against a slot rate that invalidates quotes
continuously (79 stale discards in run2). Freshness, not CPU, is the binding
constraint.

## 11. Profitability Results

*Label: Mainnet shadow, read-only exact quotes. Loan sizing via the existing
bounded exact optimizer (marginal-spread pre-filter → boundary-aware exact
multi-hop sizing over [1,000,000 … 3,000,000,000] raw); **no** fixed-size-only
evaluation and no grid search — evaluated sizes in evidence are the optimizer's
own best (1,000,000, occasionally 1,005,342).*

- 22 exact evaluations total (3 run1 + 19 run2), routes: CLMM→DAMM-V2 (×4),
  DLMM→CLMM (×3), DLMM→DLMM (×3), DLMM→DAMM-V2, CLMM→…, SOL→PUMP→SOL legs
  present among run2 hops. Sampled hop detail (run1): CLMM 1,000,000 →
  831,516 (fee 8,400, protocol 1,600) → DAMM-V2 → 996,622 (fee 2,429,
  protocol 607): gross **−3,388**.
- **Best gross result in either run: −275 lamports** (DLMM→CLMM via JUP,
  run1/run2) — negative *before* the 30,000–105,000 lamport external costs.
  Worst: −30,859. All 22 classified `UNPROFITABLE_GROSS` /
  `no_positive_size_after_modeled_costs`; 22 more rejected by the marginal
  filter with 0 sizes evaluated (fee-free upper bound already negative).
- `gross_positive_route_count=0`, `positive_routes=0`,
  `fully_costed_positive_…=0` in both runs. **No verifiable net-positive
  opportunity exists in this evidence.** Nothing was labelled executable;
  nothing reached simulation (disabled) or the builder.
- Kamino fee at minimum loan: 10 raw (floor/live); reserve available
  ≈2.94×10¹⁴ raw — liquidity is not the constraint; spread is.

## 12. Benchmarks & Acceptance Gates

Exact commands and results (this session, HEAD `3fc8d58`):

| Command | Result |
|---|---|
| `cargo build --release -p bot --bin scan_multi` | exit 0 (4m14s) |
| `./target/release/scan_multi.exe --watch-seconds 150` (run1 env §header) | exit 0; log retained (URL-redacted) |
| `./target/release/scan_multi.exe --watch-seconds 120` (run2 env) | exit 0; log retained (URL-redacted) |
| `cargo fmt --all -- --check` | **exit 0, clean** |
| `cargo test -p arb-meteora-dlmm -p arb-meteora-dlmm-pro -p arb-damm-v2 -p arb-meteora-damm-v1 -p arb-tx -p arb-kamino-klend` | **exit 0** (all suites ok) |
| `cargo test --workspace` (1st attempt) | exit 101 — **5 failures in `arb-config` only**, root-caused to *this shell's* forced shadow env (`CONFIG_PROFILE=shadow` ambient vs tests setting `APP_MODE=production`); log: `workspace-test.utf8.log`. Test-hermeticity wart (ambient-env sensitivity), not a code regression — recorded as P3. |
| `cargo test --workspace` (clean-env rerun, shadow vars removed) | **exit 0 — 1,507 passed, 0 failed, 72 suites** (`workspace-test2.utf8.log`) |
| `cargo clippy --workspace --all-targets -- -D warnings` | **exit 0, clean** |

Acceptance criteria (tasking §12) — PASS / NOT VERIFIED with evidence:

| # | Criterion | Verdict | Evidence |
|---|---|---|---|
| 1 | No unexplained decode errors | **PASS** | `decode_failed=0` lifecycle both runs; funnel `decode_rejected={}`; 1,350 hygiene rejects carry an explicit reason bucket |
| 2 | No incomplete snapshots into exact quote | **PASS** | Same-slot coherent gate at source (`snapshot.rs:652-660` + validation); 5 incomplete snapshots rejected fail-closed in run1 |
| 3 | No stuck lifecycle candidates | **PASS** | `invariant_holds=true`, pending accounted (deferred), in_flight=0 at both exits |
| 4 | No queue leaks | **PASS** (within runs) | Scheduler pending=0, expired=0, full=0 at exit; bounded job/result channels; stall watchdog present and armed |
| 5 | All WS failure classes measurable | **NOT VERIFIED** | Counters exist (acks/timeouts/disconnects/reconnects/health diagnosis) but recovery failures are newline-mangled in the log and the all-providers-cooled case emits an empty reason (§15 F-04) |
| 6 | Every profit fee has a clear source | **PASS** with P3 gaps | Snapshot source strings + stale/fallback flags per component (§9); base-fee and condensed-event Kamino provenance gaps remain |
| 7 | No positive profit from ignoring a fee | **PASS** | Zero positives claimed; after-costs ≤ gross in all 22 evals; waterfall verified previously (Part-1) and unchanged |
| 8 | No route violating Tx v1 limits | **NOT VERIFIED** on mainnet; PASS Offline | Builder constraints code+tests (§8); no mainnet route reached builder/simulation |
| 9 | Differential test for Meteora adapters where reference exists | **PASS** Offline | DLMM SDK-historical vectors + fixtures; DAMM-V2/CLMM/CPMM pinned-source parity suites; DLMM-Pro deployed-version parity **NOT VERIFIED** |
| 10 | Latency + throughput report per DEX | **NOT VERIFIED** | Aggregate percentiles measured (§10); per-DEX/per-family emission absent |
| 11 | Actual mainnet shadow run evidence | **PASS** | Two runs this pass (§4), logs retained and redacted |

## 13. Failed Tests

- Workspace test attempt 1: 5 `arb-config` failures (`devnet_cluster_prefers_…`,
  `live_gate_requires_explicit_env_authorization`,
  `load_or_default_live_json_with_conflicting_env_stays_fail_closed`,
  `min_flash_loan_fee_sf_env_override_is_honored_and_unset_is_zero`,
  `no_single_source_enables_live_submission_alone`) — all caused by ambient
  `CONFIG_PROFILE=shadow`/`APP_MODE` in the operator shell conflicting with
  test-set env. Clean-env rerun: **0 failures**. No production code path was
  implicated; the finding is test hermeticity (P3).
- No other test failures. No test was skipped, deleted, or weakened.

## 14. Unverified Areas

1. DLMM-Pro deployed program version and any live DLMM-Pro quote (no pool
   reached exact quote).
2. Any route through Tx-v1 builder + mainnet `simulateTransaction`
   (simulation off; no positive candidate).
3. Token-2022 fee-bearing mint end-to-end on mainnet (all evals fee=0).
4. Target-market coverage for SOL/USDT, WBTC/SOL, ZEC/SOL, ANT/USDC,
   NVDAx/SOL (never exact-quoted; funnel does not break out by pair).
5. Per-DEX latency/throughput; worker utilization; discovery→quote and
   WS-update→quote clean percentiles.
6. Kamino `flash_loan_fee_sf` Dec-29 (0) vs Dec-30 (= floor value)
   discrepancy — needs a dedicated read-only reserve probe.
7. Fault-injection classes not exercised live (429/403 storms, worker panic,
   queue saturation, TTL expiry under load) — code-reviewed only.
8. Helius LaserStream — not integrated; nothing verified.
9. DBC (see §11 tasking answer below in §16): no adapter, no discovery
   classification, no DBC pool in the monitored inventory, therefore no
   evidence of target-market DBC opportunities, SOL-cycle composability,
   liquidity, modes 0–5 support, dynamic/first-swap fees, transfer fees/hooks,
   migration-threshold detectability, or RPC-free hot-path quoting. **Defer**
   (§16); no ADR created because the evidence does not support proceeding.
   The prior deep audit's §F porting plan remains the correct blueprint if
   this is revisited.

## 15. Risks Ranked P0/P1/P2/P3

| Finding | Severity | Evidence | Root Cause | Proposed Fix | Validation |
|---|---|---|---|---|---|
| F-01 WS slot-stream death poisons all quoting; HTTP watermark recovery ineffective in practice | **P1** | Run1: feed-1 `slotSubscribe stream ended`; 86/97 rejects "RPC recovery required"; recovery failed 28×, succeeded 1×; head slot frozen 487,756,264 across 4 heartbeats; zero exact quotes after +13 s | Recovery requires a Clock fetch from a non-cooled provider (`snapshot.rs:356-390`); during the incident providers were cooldown-filtered or transport-erroring ("error sending request"); workers fail closed while uncertain by design, so one shard's stream end = total quote outage until recovery lands | (a) Exempt Clock-watermark recovery from quote-provider cooldowns (dedicated probe budget on primary); (b) per-shard slot head so one dead slot stream doesn't freeze the store head; (c) classify recovery failures (transport/429/cooldown/lag) as counters, not prose; (d) backoff+jitter instead of fixed 2 s retry | Fault-injection: kill slotSubscribe in a shadow run; assert recovery ≤ N slots and exact quotes resume; counters increment per class |
| F-02 Quote pipeline throughput ≪ freshness horizon | **P1** | Run2: exec p50 0.79 s/p95 3.65 s; 79 stale discards; 135/141 routes still deferred at end; AIMD window shrank 8→5; run1 scheduler wait p50 95.8 s | Coherent same-slot snapshot fetch (multi-provider, multi-attempt) dominates; AIMD treats provider latency as congestion and shrinks dispatch; WS updates invalidate in-flight quotes faster than they retire | Profile snapshot fetch round-trips per route (batching/Clock-pin reuse); floor the AIMD window at worker count; consider dispatching only routes whose pools updated since last quote (already tiered — extend to suppress re-dispatch of untouched routes); emit per-family exec percentiles first, then tune | Benchmark: same 141-route inventory, healthy WS, 120 s: stale-discard rate and exact-quotes/min before/after; accuracy (amount-out on fixed snapshots) unchanged |
| F-03 Targeted inventory ≠ tasked target markets; coverage unmeasurable per pair | **P1** | `targeted-local-inventory` 9,307 pools → 141 routes; exact quotes for only 6 intermediate mints; SOL/USDT, WBTC/SOL, ZEC/SOL, ANT/USDC, NVDAx/SOL never exact-quoted | Universe is a local inventory file + WSOL graph, not the curated pair list; funnel has no per-pair breakout | Build the curated-pair inventory (the 8 named markets) as an explicit mode; emit per-pair funnel (discovered→quoted→evaluated) so coverage is auditable | Shadow run proving each named pair reaches (or explicitly fails) exact-quote stage with a typed reason |
| F-04 Recovery-failure observability broken | P2 | Log lines split mid-sentence (embedded `\n` in RPC error text, `snapshot.rs:362-368` → `entry.rs:2147-2152` eprintln); all-cooled case yields empty failure list ("…watermark: " then nothing), 28 occurrences in run1 | Error `Display` contains newlines; cooldown-filtered providers contribute no failure entry (`snapshot.rs:356-359,390-394`) | Sanitize `\n`/`\r` at log sites; push an explicit "all N providers in cooldown (skipped)" failure entry; count classes (F-01c) | Unit test for the summary builder; rerun F-01 fault injection and grep single-line classified failures |
| F-05 Dependency WS connect phase can burn minutes | P2 | Run1: 56 dependency accounts skipped × 10 s timeouts each; run2: 0 (environment-dependent public endpoints) | Per-account dependency connection attempts against unreachable fallback endpoints before quoting | Parallelize with a global connect deadline; skip endpoints that failed warmup; circuit-break per endpoint | Cold-start timing in shadow with fallbacks down: ready ≤ warmup+budget |
| F-06 Condensed route event drops fee provenance | P3 | `route_reevaluated` carries reserve/effective fee_sf but not `flash_loan_fee_source`; base fee has no source/slot field | Field selection at `entry.rs:3052-3060` | Add source fields to the condensed event | Snapshot-schema test asserting source presence per component |
| F-07 Exec-latency samples conflate fast-rejects with real quotes | P3 | Run1 exec p50=44 µs while `quote_duration_p95`=1.87 s | Single sample set for both populations (`scheduler.rs:489`) | Split samples by outcome class (quoted vs fast-reject) | Unit test + run1-shape replay |
| F-08 Tests sensitive to ambient env | P3 | Workspace attempt 1: 5 `arb-config` failures from shell `CONFIG_PROFILE=shadow` | Tests mutate/read process env without full isolation | Snapshot+restore the conflicting keys in `arb-config` tests (env guard) | `CONFIG_PROFILE=shadow cargo test --workspace` green |
| F-09 DAMM-V1 stable/partner/Token-2022 fail-closed (coverage) | P2 | `arb-meteora-damm-v1/src/lib.rs:556-562` rejects | Pinned quote crate lacks stable/partner modelling | Separate adapter task with differential vectors vs TS SDK (never copy Invent wrapper semantics blindly) | Differential fixtures incl. stable pools |
| F-10 DLMM `split_fee` pin attribution delta | P3 | Prior deep audit §D1: upstream changed LO fee split after pin `1532e54`; amount-out/net unaffected | Pin age | Reviewed pin-bump task revalidating 76 tests + golden fixtures | Fixture suite green on new pin; attribution-only diffs expected |
| F-11 Kamino fee_sf Dec-29 vs Dec-30 discrepancy | P3 | §9 item 1 | Unknown (governance change vs different reserve vs probe difference) | Read-only reserve probe across all 8–10 active reserves, record sf+slot | Probe output appended to next report; floor disposition confirmed |

No P0 (safety or correctness-of-submission) issues were found: fail-closed
behaviour held in every fault observed, and no path can sign/submit from the
scanner.

## 16. Recommended Next Actions

**Explicit answers:**

- **Ready for Mainnet Shadow?** Yes — for continued *read-only* shadow (that
  is what ran, safely, twice). **Not** ready for the next stage
  (simulation-on / canary path) until F-01…F-03 are addressed and criteria
  5, 8, 10 move from NOT VERIFIED.
- **Scanner finds genuinely valuable pools?** NOT VERIFIED. The universe is
  broad but exact-quote coverage was 19/141 routes over 6 mints; the five
  other tasked markets never reached exact quote.
- **Quote Engine reliable?** Offline differential parity PASS; mainnet quotes
  are fail-closed and coherent when WS is healthy, but availability collapses
  under a single shard fault (F-01) and throughput trails freshness (F-02).
- **Fees accurate + fresh?** Substantially yes: every component carries a
  source label and stale/fallback flags, Kamino fee is reserve-derived with
  an opt-in conservative floor, DEX fees are inside `amount_out`, ATA rent is
  separated. Gaps: F-06, F-11, and fallback-snapshot admission is unproven
  for a positive candidate.
- **Any verifiable net-positive opportunities?** **None.** Best gross −275
  lamports (before 30k–105k external costs) across 22 exact evaluations;
  22 more routes died at the marginal filter.
- **What blocks the next stage?** F-01 (WS/recovery resilience), F-02
  (quote throughput vs freshness), F-03 (curated coverage), and the
  NOT VERIFIED criteria 5/8/10.
- **DBC now or defer?** **Defer.** No adapter, no discovery, no inventory
  presence, no opportunity evidence for any target market; building it now
  would be exactly the unproven port the guardrails forbid. Revisit via the
  prior audit's §F plan (ADR + decode/quote-first crate + TS-SDK differential
  vectors) only when a DBC-inclusive inventory shows real SOL-cycle routes.

**Top 3 tasks (quality + performance):**

1. **WS resilience & recovery (F-01+F-04+F-05):** cooldown-exempt Clock
   recovery, per-shard slot heads, classified recovery counters,
   newline-safe logs, bounded parallel dependency connects. This is the
   difference between a scanner that quotes for 3.5 minutes and one that
   quotes continuously.
2. **Snapshot-fetch latency + scheduler tuning (F-02+F-07):** profile and
   cut coherent-snapshot round trips, floor the AIMD window at worker count,
   split exec samples by outcome, emit per-DEX percentiles (criterion 10).
3. **Curated target-pair inventory + per-pair funnel (F-03+F-11):** the 8
   named markets as a first-class mode with per-pair discovered→quoted→
   evaluated accounting, plus a read-only Kamino reserve fee probe to close
   the fee_sf discrepancy.

**Approvals needed before any execution-stage work:** F-09/F-10/F-11 items
and any simulation-on run are read-only and safe to propose, but enabling
`SCAN_SIMULATE=1`, any builder-path exercise against mainnet simulation, and
any DBC crate creation each need explicit human approval per repo rules.
Nothing in this pass requires or requests live-submission enablement (which
remains hard-disabled in code regardless).

---

*Evidence retained under `artifacts/shadow-readiness-20261230/`
(`run1.utf8.log`, `run2.utf8.log`, `workspace-test.utf8.log` = contaminated-env
attempt, `workspace-test2.utf8.log` = clean 1,507-pass run; RPC URLs redacted,
hostnames in shard labels only). Code changes in this pass: **none** — this
report and the evidence directory are the only additions.*
