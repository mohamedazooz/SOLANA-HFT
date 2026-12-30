# Sprint 1 — Mainnet Shadow Full Audit & Remediation Plan

**Date:** 2026-12-30  
**Base:** `main` at `2a9fbef0a004a6b3d325a01532ac97192a24cf73`  
**Branch:** `sprint-1/mainnet-shadow-full-20261230`  
**Scope:** Full review, evidence-driven fixes, regression tests, and reproducible reports  
**Network:** Mainnet Shadow (read-only; simulation disabled unless separately approved)  
**Providers:** Existing configured providers only  
**Authorization boundary:** No PR merge to `main`; no Mainnet Live, signer enablement, signing, transaction submission, or live-policy relaxation.

## 1. Baseline verification

- GitHub default branch `main` resolved to the exact base SHA above.
- Repository default branch: `main`.
- No open PRs were returned by GitHub search at audit time.
- Existing fail-closed posture is documented in `README.md`: `AppMode::Shadow`, `enable_live_submit=false`, `SignerBackend::Disabled`.
- Mainnet live is hard-disabled in both config validation and executor policy by `MAINNET_LIVE_EXECUTION_DISABLED`.
- No code or configuration change in this Sprint may weaken these gates.

## 2. Knowledge-base source of truth

The live knowledge repository is `mohamedazooz/solana-info`, default branch `main` at `ebbba93574ac872d1a788209885a776d67899927`.

Canonical paths (not the obsolete `knowledge-main/...` prefix):
- `Solana-DeFi-Knowledge/AGENTS.md`
- `Solana-DeFi-Knowledge/KNOWLEDGE_INDEX.md`
- `Solana-DeFi-Knowledge/03-ARBITRAGE-HFT/PROTOCOL-QUOTE-MATH.md`
- `Solana-DeFi-Knowledge/03-ARBITRAGE-HFT/ATOMIC-ARBITRAGE-AND-FEE-LEDGER.md`
- `Solana-DeFi-Knowledge/03-ARBITRAGE-HFT/SOLANA-HFT-INTEGRATION.md`
- `Solana-DeFi-Knowledge/03-ARBITRAGE-HFT/HFT-FUNCTION-CATALOG.md`
- `Solana-DeFi-Knowledge/04-REFERENCES/SOURCE-VERSION-MANIFEST.md`

Rules to preserve:
1. Re-verify current pinned SDK/program source before changing protocol math or account layouts.
2. Use integer/fixed-point checked arithmetic in execution decisions; no floating-point financial decisions.
3. Unknown fee inputs remain unknown and reject admission; never coerce unknown to zero.
4. Use one immutable coherent snapshot for every leg; stale, missing, mixed-slot, forked, or unsupported state rejects.
5. Keep discovery, ingestion, quote/optimizer, instruction construction, and execution policy in their assigned layers.
6. WebSocket JSON-RPC remains the ingestion path; do not add Yellowstone/gRPC or a paid provider in this Sprint.

## 3. Baseline evidence observed

### Existing CI for base SHA
GitHub Actions runs associated with the base SHA reported success for:
- Architecture Boundaries
- Security Audit
- Transaction Compatibility
- DLMM Quote Tests
- Arbitrage Economics
- Rust CI (two workflows)

Two non-green workflow results require separate diagnosis:
- Deploy to VPS: build/format/clippy/workspace tests/release artifact succeeded; the SSH deploy-and-restart step failed. This is a deployment-stage failure, not a compile/test failure. Obtain the exact job log before attributing root cause.
- Devnet smoke workflow: failed. The available job listing did not expose job details; classify root cause as unknown until the run log is retrieved.

Combined commit status endpoint returned no legacy status entries; Actions workflow conclusions above are the available evidence.

### Existing Mainnet Shadow evidence (historical; not a new run)
The 2026-12-30 readiness report records:
- 22 exact evaluations, zero gross-positive and zero net-positive opportunities.
- Best gross result: -275 lamports before external costs.
- No candidate reached transaction building or simulation; simulation was disabled.
- Main bottlenecks: RPC snapshot fetch latency and stale/revision churn.
- ANT/USDC and NVDAx/SOL pools were found in live discovery but absent from local inventory.
- JUP/SOL stale-deferred, ZEC/SOL route graph disconnected, WSOL/PUMP deferred.
- Several coverage/latency/fault criteria remain NOT VERIFIED.

The Phase-3 report records historical stage metrics (run-specific): account batch fetch p50 119ms / p95 601ms; provider attempt p50 128ms / p95 625ms; snapshot assembly and validation are much smaller CPU costs. These are not current Sprint measurements.

### Evidence consistency warning
The Phase-3 narrative identifies an earlier working base `3fc8d58` plus uncommitted Phase-2 changes, while the current merged HEAD is `2a9fbef0`. Do not treat the narrative base label as the final source revision. Re-run tests and regenerate evidence on this Sprint branch's exact HEAD.

## 4. Workstreams and execution order

### S1-A — Reproducible baseline and repository integrity
- Capture exact base/branch HEAD, working tree status, toolchain, Cargo.lock state, and workflow run IDs.
- Retrieve failed Deploy-to-VPS and Devnet-smoke logs; distinguish infrastructure, credential, disk, service, and application failures.
- Check deployment target disk and service state before any redeploy; do not deploy as part of this Sprint unless explicitly authorized.
- Confirm no secrets, RPC URLs, key material, or signer material enter reports/artifacts.

**Exit:** exact source SHA and environment manifest; all baseline failures classified or explicitly NOT VERIFIED.

### S1-B — Discovery and inventory coverage
- Trace source path from pool discovery → local inventory → curated markets → route graph → scheduler → exact quote.
- Add evidence-backed discovery refresh for ANT/USDC and NVDAx/SOL using existing configured provider/data paths.
- Determine why ZEC/SOL has no loan cycle and why WSOL/PUMP remains deferred.
- For each of the eight curated markets emit a complete typed funnel: discovered pools → supported pools → route candidates → dispatched → exact quote → gross result → net result / typed rejection.
- Do not hard-code pool addresses or label an empty local inventory as proof that no pool exists.

**Exit:** every curated market has a terminal typed state and an explainable count; no silent market disappearance.

### S1-C — Snapshot freshness and provider latency
- Trace WebSocket update/revision → dependency index → quote task → RPC batch fetch → snapshot coherence validation.
- Measure provider selection, batch fetch, provider attempts, assembly, validation, queue wait, genuine quote execution, and stale fast-rejects separately.
- Check same-provider/same-slot consistency, slot/write-version ordering, duplicate updates, reconnect, slot dead/fork handling, and bounded recovery.
- Determine whether batching, dependency/account cache reuse, or route prioritization can reduce RPC fetches without relaxing snapshot coherence.
- Keep provider rotation/failover bounded and observable; never turn stale fallback into a positive quote.

**Exit:** before/after measurements on the same market set and run window; stale rejection remains fail-closed; no regression in quote parity.

### S1-D — Quote math, sizing, and fee ledger
- Audit each adapter against the exact pinned source/version and the knowledge-base source manifest.
- Verify exact-in/exact-out, DLMM bin traversal/bitmap extension, DAMM v2 and Raydium model separation, Token-2022 transfer fee/hooks, and Kamino reserve-specific flash fee.
- Verify the normalized quote contract and provenance: slot, account set/version, SDK/program version, amounts, fee denomination, fee-included status, and required remaining accounts.
- Verify bounded integer sizing around bin/tick/fee boundaries and reject unknown or incomplete fee components.
- Reconcile embedded DEX fees exactly once; separately account for transfer fees, flash fee, base fee, priority fee, Jito tip, and other costs.
- Do not change strategy thresholds to manufacture opportunities.

**Exit:** differential/golden vectors pass; ledger has no double subtraction; all unknown cost paths reject.

### S1-E — Transaction planning and simulation readiness (no broadcast)
- Audit final instruction ordering, Kamino borrow/repay index, token/ATA/WSOL setup, Token-2022 remaining accounts, account metas, transaction format limits, CU and loaded-account-data budgets.
- Validate that only a final compiled transaction is eligible for simulation; a quote-only estimate is not transaction simulation evidence.
- In this Sprint keep `SCAN_SIMULATE=0`; no mainnet `simulateTransaction` call unless separately approved.
- Offline transaction serialization/validation tests may run without a signer or broadcast.
- Preserve ambiguous-send idempotency protections and ensure the scanner cannot access the submit path.

**Exit:** offline transaction contract tests pass; live-submit policy unchanged; no signed or submitted transaction.

### S1-F — Shadow soak and operational evidence
- Run bounded read-only Mainnet Shadow windows using existing providers and explicit safe environment.
- Record UTC start/end, base SHA, host label (not full URL), provider health, slot range, market funnel, stage latency, stale discards, error classes, and process exit.
- Scrub credentials and full RPC URLs before retention.
- Compare healthy and controlled client-local WS fault windows only if the existing fault-injection mechanism is enabled explicitly for that run.
- No provider-wide disruption, no external target fault injection, no signing, no submission.

**Exit:** reproducible logs/reports; every acceptance item PASS or NOT VERIFIED; no fabricated profitability claim.

## 5. Required test matrix

### Static and workspace gates
- `cargo fmt --all -- --check`
- `cargo check --workspace --all-targets --locked`
- `cargo clippy --workspace --all-targets --locked -- -D warnings`
- `cargo test --workspace --all-targets --locked`
- Release build for the scanner and bot binaries used in the run.
- Run tests with a hostile ambient environment containing shadow/profile/provider/fault-injection variables to prove test hermeticity.

### Discovery / state
- Curated market pair orientation and mint identity tests.
- Empty inventory vs unsupported pool vs disconnected graph classification.
- ANT/NVDAx inventory ingestion regression fixtures.
- Duplicate, out-of-order, stale, same-slot/different-provider, mixed-slot, fork/SLOT_DEAD, missing-account and reconnect tests.
- Single-shard failure vs all-provider outage; bounded recovery and explicit error-class counters.
- Route revision changes cancel obsolete tasks before expensive RPC fetch.

### Quote / accounting
- Differential exact-in/out vectors against pinned official SDK/library versions.
- DLMM negative bin IDs, active-bin direction, bin-array boundary, sparse bitmap and bitmap extension.
- Dynamic fee and rounding boundary vectors.
- Token-2022 transfer-fee and transfer-hook fail-closed tests.
- Kamino per-reserve fee, zero fee, nonzero fee, minimum floor, disabled sentinel and borrow/repay index tests.
- Fee ledger tests proving each fee is accounted once and unknown is never zero.
- Integer sizing boundary tests; no floating-point execution decisions.

### Transaction / safety
- Account-meta and writable/read-only correctness.
- Instruction order and flash repay index after all inserted instructions.
- Legacy/v0/v1 serialization limits according to the exact transaction format selected by code.
- CU and loaded-account-data limit tests; simulation-derived budget is not inferred from historical runs.
- Kill switch blocks before transport; mainnet live config rejected; disabled signer cannot sign; shadow scanner cannot submit.
- Ambiguous submission cannot create a second signature (regression test only; no send is performed).

## 6. Performance acceptance criteria

Record baseline and Sprint result with identical route set, provider set, watch duration, and machine class:
- RPC batch fetch p50/p95/p99.
- Provider attempt p50/p95/p99.
- Quote execution p50/p95/p99, separated into exact quotes and fast rejects.
- WS update → quote completion latency where timestamp provenance supports it.
- Exact quotes/minute and per-DEX/per-market counts.
- Stale/revision-cancelled counts and ratio.
- Queue wait, scheduler window, worker utilization if directly measurable.
- Provider recovery latency and categorized failure counts.

Do not set arbitrary pass thresholds before establishing a reproducible baseline. Any target must be justified by observed slot freshness and measured route complexity. Correctness and freshness take priority over raw throughput.

## 7. Evidence artifacts to produce

Under `docs/reports/sprint-1/` and `artifacts/sprint-1/`:
1. `BASELINE.md` — exact SHAs, workflow run IDs, toolchain, repo state, failure classifications.
2. `KNOWLEDGE-MAP.md` — exact KB files, source labels, upstream version pins, HFT code mapping.
3. `DISCOVERY-COVERAGE.md` — per-market funnel and typed terminal reasons.
4. `SNAPSHOT-LATENCY.md` — stage timing, freshness, recovery, stale cancellation.
5. `QUOTE-AND-FEE-AUDIT.md` — protocol parity, fee ledger, unresolved version-sensitive points.
6. `TRANSACTION-SAFETY.md` — offline build contract, simulation status, no-submit proof.
7. `TEST-REPORT.md` — exact commands, exit codes, counts, environment controls.
8. `SHADOW-RUN-REPORT.md` — scrubbed run metadata, logs, market outcomes, performance.
9. `SPRINT-1-FINAL.md` — severity-ranked findings, changed files, before/after evidence, remaining NOT VERIFIED items, next gates.

Every claim must be tagged as observed, derived, recommended, or NOT VERIFIED. Never store credentials or unredacted endpoint URLs.

## 8. Acceptance and stop conditions

Sprint 1 is complete only when:
- All static/workspace tests pass on the Sprint branch's final SHA, or each exception is documented and accepted as a blocker.
- Every market has a typed coverage result.
- No stale/incomplete/mixed snapshot can pass into exact quote.
- Quote parity and fee-ledger invariants pass for touched adapters.
- Shadow runs remain read-only and produce scrubbed evidence.
- No unexplained CI/deploy failure is represented as success.
- No profitability claim is made without positive net evidence and reproducibility.
- Mainnet live remains hard-disabled; signer remains disabled; no PR is merged.

Stop immediately on: secret exposure, unexpected signer availability, any transaction signature/broadcast, a fail-open stale-state path, fee field silently defaulted to zero, or any proposed change that weakens live gates.

## 9. Approval boundaries

This branch is the isolated Sprint workspace. A pull request may be prepared for review after implementation and evidence are complete, but it must remain unmerged until the user explicitly approves. No Mainnet Live enablement or transaction submission is included in Sprint 1.
