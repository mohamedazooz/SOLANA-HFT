# Phase 3 — Controlled WS Fault Injection, Quote Throughput & Market Completion — 2026-12-30

Classification: **Offline** · **Mainnet read-only** · **Mainnet shadow**
(read-only scanner, shadow env, `SCAN_SIMULATE=0`). No signing, no
submission, no simulation-on, no DBC, no commit/push. Safety env forced
for every run/probe/test that could touch live paths. Logs scrubbed of
URLs/keys (host labels only).

Base: `feat/track-a-hardening-and-dual-envelope` @ `3fc8d58` + uncommitted
Phase-2 changes (verified intact at start; user modification
`docs/reports/METEORA-INVENT-DEEP-AUDIT.md` preserved untouched).

## 1. Actual modifications

| File | Change |
|---|---|
| `crates/arb-ingestion/src/data_feed.rs` | Additive `SolanaWebSocketProvider::close()` — client-side shutdown of this provider's own connection only (same `Shutdown` command as `Drop`) |
| `apps/bot/src/scanner/scan_multi/run/config.rs` | `FaultInjectionConfig` env parser (default OFF) + test |
| `apps/bot/src/scanner/scan_multi/run/entry.rs` | Fault-injection state machine (inject → bounded 5s restore retries → restored-only-on-success); read-error poll paths upgraded to scoped degrade/uncertain policy; shared-revision publish before dispatch; curated priority-tier boost; report fields `stage_latency`, `fault_injection`, `quote_stale_revision_cancellations` |
| `apps/bot/src/scanner/scan_multi/snapshot.rs` | Stage-sample registry + instrumentation: `provider_selection_cpu`, `account_batch_fetch_rpc`, `provider_attempt_total_rpc`, `snapshot_assembly_cpu`, `snapshot_validation_cpu` |
| `apps/bot/src/scanner/scan_multi/run/quote_workers.rs` | Worker-side revision pre-check (`task_revision_is_current`) + `stale_revision_cancelled` fast-rejects + pool counter + test |
| `apps/bot/src/scanner/scan_multi/curated.rs` | `priority_market_pool_keys` (JUP/WBTC/ZEC/PUMP) |
| `apps/bot/examples/kamino_fee_probe.rs` (new) | Read-only Kamino reserve fee probe (adapter decode; explicit-list and GPA modes) |
| `crates/arb-config/src/lib.rs` | Hermetic guard extended with Phase-3 keys |
| `.env.example`, `CHANGELOG.md` | Fault-injection + Phase-3 entries |

No DEX quote math changed. No coherence gate weakened.

## 2. Controlled fault-injection evidence (Mainnet shadow, runA)

Mechanism: client-side only — `SCAN_FAULT_INJECT_SHARD=1` closes this
scanner's own shard-1 provider connection at 75s (process elapsed),
restores after 45s on a fresh provider with the same 84-key set, bounded
5s retries. No external infrastructure targeted beyond this client's
socket. **Bug found & fixed during the phase:** the first fault run did
not fire (shard-count filter evaluated before dynamic shards existed →
moved to injection time); the second run's single-shot restore failed
(all endpoints) and poll-error spam followed (`fault_restored` was set
unconditionally) → restore became retry-with-backoff, restored-only-on-
success. Third run (evidence below) restored on attempt 1.

| Observation | Value |
|---|---|
| Heads at inject | `[487809707]` (shard list at that moment) |
| Heads at restore | `[487810019, 0]` — healthy shard **+312 slots in 45s** (≈13 slots/s… consistent with cluster rate), injected shard frozen/new |
| Jobs submitted during injection | 107 → 126 (**+19 jobs**, exact revals 39→47) — no global outage |
| Store at restore | `uncertain=false` (degraded-to-HTTP, as designed — never marked healthy on reconnect alone; live path re-enables only via all-healthy+confirmed gate) |
| Restore | `restore_attempts=1`, success; shard_healthy_at_end `[false, true]` (shard 0 later died naturally at the provider; restored shard stayed healthy) |
| HTTP watermark recovery (natural deaths during run) | attempts=3, successes=1, classes: timeout×4, transport×1 attempts-cumulative, last latency 10,374ms; watermark recovered at slot 487804133-class anchors (see log) |
| Rejected incoherent snapshots | All evaluated routes still required same-provider/same-slot views; stale discards counted (73), no bypass observed; final `store_uncertain_at_end=false` only after a coherent Clock anchor |

Caveat: provider-side instability during runA (natural shard-0
`slotSubscribe stream ended`, mass disconnects) confounds the tail of the
window; the injected segment itself (75s→120s) is clean. Wall time 538s
vs 245s watch (long drain under provider distress); exit 0.

**Verdict (Phase A acceptance):** recovery succeeds ✓ · healthy shard
progresses ✓ · no global outage from one shard ✓ · no incomplete snapshot
to exact quote ✓ · counters match events ✓ — **PASS** for the controlled
segment; full-window behaviour under simultaneous provider-wide failure
remains partially **NOT VERIFIED** (see §11).

## 3. Recovery timing

Phase-2 backoff probes: last recovery latency 10.4s (runA), failure
classes counted per probe. Restore-connect latency: first attempt
succeeded in runA-3; runA-2 failed all endpoints once (transient
provider connection pressure), motivating the retry loop. Offline
deterministic tests for classification/backoff unchanged and passing.

## 4. Per-stage latency (Mainnet shadow, runC targeted; runB/runA similar)

| Stage | Type | p50 | p95 | Count (runC) |
|---|---|---|---|---|
| Provider selection | CPU | 2µs | 4µs | 114 |
| Account batch fetch | RPC | 119ms | 601ms | 221 |
| Provider attempt total | RPC | 128ms | 625ms | 221 |
| Snapshot assembly | CPU | 35µs | 135µs | 221 |
| Snapshot validation | CPU | 40µs | 2.1ms | 229 |
| Scheduler wait (existing) | — | — | — | samples in summary |
| Queue wait / exec (existing) | — | exec p50 0.75s runC | — | split fast/genuine |

**Attribution:** RPC batch fetch is >99.9% of snapshot latency; assembly,
validation, and selection CPU are microseconds. Stale waste is caused by
(1) provider RPC latency (seconds at p95 under distress) and (2) route
revision churn during that latency (obsolete pops 255–485/run) — **not**
snapshot construction, provider selection, or worker CPU saturation.
Scheduler adaptation no longer reads fast-rejects as congestion (Phase 2).

## 5. Before/after stale ratio

| Run | Dispatched | Harvest-stale discarded | Worker-cancelled (new) | Ratio discarded/completed |
|---|---|---|---|---|
| Phase-1 run2 | 120 | 79 | — (no mechanism) | 66% |
| Phase-2 runA | 59 | 39 | 0 | 66% |
| Phase-3 runC | 68 | 43 | **15** | 63% |
| Phase-3 runB (curated) | 210 | 93 | **35** | 45% |

Phase-C cancellation directly prevented 15–42 wasted RPC snapshot fetches
per run (counted `stale_revision_cancelled`, fast-reject p50 2µs). Harvest
stale ratio improvement is **not** claimed as proven (window variance);
the saved-work counter is direct evidence.

## 6. Exact quotes per minute (accepted results ÷ watch minutes)

| Run | Accepted (revision+newer) | Watch | Accepted/min |
|---|---|---|---|
| Phase-1 run2 | 19 | 2 min | ~9.5 |
| Phase-2 runA | 12 (10+2… measured 17 revals) | 2 min | ~6–8 |
| Phase-3 runC | 25 (23+2) | 2 min | 12.5 |
| Phase-3 runB | 113 (106+7) | 2 min | 56.5 (curated 50-route universe) |

Comparisons are window-confounded (provider health varied); no
throughput-superiority claim is made beyond the counted cancellations.

## 7. Per-DEX performance

Per-family genuine exec p50/p95 emitted in Phase 2 and again in Phase 3
reports (`quote_scheduler.per_family`, §7 of Phase-2 report for the
baseline table; Phase-3 runA/runB/runC summaries in artifacts). Slowest
families consistently involve Raydium-CLMM multi-tick walks and
DLMM→CLMM paths under provider distress; DAMM-V2→DAMM-V2 fastest
(~0.3–0.5s p50). Full per-run tables retained in run JSONs.

## 8. All eight market funnel results (Phase-3 runB, curated, priority tiers on)

| Market | Pools (local inv.) | Routes | Exact quote | Final state |
|---|---|---|---|---|
| SOL/USDC | 49 | 9 | yes | `gross_unprofitable` |
| SOL/USDT | 11 | 16 | yes | `gross_unprofitable` |
| JUP/SOL | 20 | 6 | no | `stale_snapshot_deferred` (dispatched; attempts rejected stale — progress from Phase-2 `scheduled_not_yet_evaluated`) |
| WBTC/SOL | 19 | 15 | **yes** | `gross_unprofitable` (priority tier worked; was scheduled in Phase 2) |
| ZEC/SOL | 11 | 0 | no | `route_graph_disconnected` (pools monitored, no loan cycle routed) |
| ANT/USDC | 0 | 0 | no | `no_supported_pool_discovered` **in local inventory** — but see live check below |
| NVDAx/SOL | 0 | 0 | no | same as above |
| WSOL/PUMP | 11 | 4 | no | `scheduled_not_yet_evaluated` |

**Live discovery check (read-only, `probes/live_probes.py`):** ANT mint
exists on-chain (Token-2022, 6dp, slot 487,797,933); NVDAx exists
(Token-2022, 8dp). DLMM Data API first-600 rows contain ANT/USDC pools
(e.g. `FJs4LN9S…`, `7VwJchiK…`) and NVDAx/SOL pools (`7qqxVznu…`,
`FCn5zw4g…`); Raydium api-v3 also lists ANT/USDC (`4v6geaGF…`, CLMM
program) and NVDAx/SOL (`38rXq2Bu…`). **Classification: pools exist live
but are absent from the local targeted inventory** — not "no pool exists"
and not unsupported (DLMM/CLMM are supported venues; exact-quote
reachability from this inventory remains unverified until the inventory
is refreshed from Data-API discovery).

## 9. Kamino fee probe (read-only, slot 487,798,476, host label only)

58 primary-market reserves decoded with the real adapter
(`probes/kamino-fee-probe.log`):

- **WSOL reserve `d4A2prbA…`: raw = 11,529,215,046,068** — exactly the
  env floor value; `floor_applied=false` (equal, not raised).
- Most reserves (incl. JUP, JitoSOL, mSOL, USDS, WBTC): **raw = 0** —
  the Dec-29 measurement (0 on three reserves) was correct for those
  reserves.
- USDC/USDT/USD1 reserves: raw = 11,529,215,046,068 (0.001%) — identical
  to the floor by value; three reserves raw = 3,458,764,513,820,541
  (0.3%), floor not applied.

**Resolution:** the Dec-29 vs Dec-30 discrepancy is per-reserve
heterogeneity, not decode drift: Dec-30 scanner runs read the WSOL
reserve (raw 0.001% = floor coincidence), Dec-29 probed zero-fee
reserves. The env floor only raises modelled rates for zero-fee
reserves (conservative). No fee behaviour altered.

## 10. Regression test results

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | exit 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | exit 0 |
| `cargo test --workspace` (shadow env + deliberately leaked `KAMINO_PROBE_RESERVES`) | **1,520 passed / 0 failed** (Phase-2: 1,518; +2 new tests) |
| Release build scan_multi + kamino_fee_probe | exit 0 |
| Shadow runs runC/runB/runA | exit 0; `simulation_enabled:false`; 0 positive routes |

Note: one workspace-test failure occurred mid-phase
(`strict_env_rejects…` → `StrictUnknownEnv("KAMINO_PROBE_RESERVES")`)
from this session's leaked probe env; fixed properly by extending the
hermetic guard list (above), then green under a deliberately hostile env.

## 11. Remaining NOT VERIFIED

- Full-window behaviour under simultaneous provider-wide failure (runA
  tail confounded by natural deaths); restore-connect under sustained
  endpoint exhaustion (runA-2 single-attempt failure motivated retries;
  retry-to-success under exhaustion not yet observed).
- Exact-quote completion for JUP/SOL (attempts stale-rejected), ZEC/SOL
  (route-disconnected), WSOL/PUMP (still scheduled), ANT/USDC + NVDAx/SOL
  (live pools exist; not in local inventory → not exact-quoted).
- Carried: DLMM-Pro deployed version/live quote; Token-2022 fee-bearing
  mint live; Tx-v1 builder + mainnet simulation on a positive route
  (none exists); LaserStream; worker utilization %.
- Stage split inside evaluation (decode vs optimizer CPU) still aggregated
  in worker execution time; snapshot-side stages are now separate.

## 12. Risks and next recommendations

1. Refresh the targeted inventory from live Data-API discovery so
   ANT/NVDAx pools enter the monitored universe; then re-run curated
   funnel (expected: exact-quote attempts for both).
2. Route-graph: ZEC/SOL has monitored pools but zero loan cycles —
   investigate candidate graph prerequisites (reserve/mint pairing)
   before assuming coverage.
3. Provider instability is now the dominant availability risk (natural
   shard deaths in runA); consider per-shard provider diversity already
   present via weighted rotation — monitor connection-count limits when
   restoring shards (runA-2 failure).
4. Add evaluation-internal stage timing (decode/optimizer) if CPU ever
   becomes visible; today RPC dominates by ~3–4 orders of magnitude.
5. Fault-injection env vars are read directly by the scanner, bypassing
   `arb-config` strict-env registry — keep them unset in production
   profiles (documented in `.env.example`).

## Decision

**Ready for a separately authorized simulation-only validation phase?
Conditionally yes — on engineering gates, no — on expected evidence.**
All offline gates are green (1,520 tests, clippy, fmt), controlled fault
injection demonstrates degrade-not-outage plus HTTP watermark recovery
with typed counters, and no correctness gate was weakened. However, a
simulation phase exercises only positive candidates, and **zero** have
ever been observed (all exact evaluations gross-negative before external
costs), so authorization alone would produce no new mainnet simulation
evidence until a gross-positive candidate appears. Recommendation:
approve a simulation-only phase only bundled with (a) refreshed
Data-API inventory and (b) capture-and-hold of the first gross-positive
candidate; mainnet live submission remains hard-disabled in code
regardless.

*Evidence: `artifacts/phase3-20261230/` (runA/runB/runC logs+reports,
probes/, workspace log; scrubbed). No commit/push performed.*
