# ADR 0003: Institutional Cost, Ledger, Continuity, and Execution Architecture

**Status:** Accepted  
**Date:** 2026-12-06  

## Context
The pre-institutional workspace had several operational and accounting gaps documented in `docs/archive/INSTITUTIONAL-TRANSFORMATION-PLAN.md` and `docs/archive/BLOCKERS-AUDIT.md` (see `docs/audit/DISCOVERY_AUDIT.md` for current status):
1. Unmanaged `.github/workflows/antigravity-agent.yml` with `contents: write` and `curl | bash`.
2. Ambiguous `0 = unlimited/disabled` risk caps (`max_notional_raw`, `max_priority_fee_lamports`, `max_tip_lamports`, `max_daily_loss_lamports`, `max_trades_per_minute`) and permissive defaults (`max_slot_skew = 0`, `max_slippage_bps = 0`, `compute_unit_limit = 1_400_000`).
3. Fixed single-signature base fee (`5_000`), unvalidated static valuation fallback during reconciliation, and single-entry realized PnL records with O(n) file rewrites.
4. Brittle `has_current_snapshot` boolean wedging on ingestion backpressure/uncertainty until a WebSocket reconnect occurred.
5. Duplicated HTTP/simulation logic across `apps/bot`, `scanner/scan_multi`, and `examples/probe.rs`.

## Decision
1. **Security & CI (Phase 0)**: Deleted `antigravity-agent.yml`, enforced `contents: read` across all workflows, added `gitleaks`, `cargo-audit`, and `cargo-deny` (`deny.toml`), added `SignerBackend::EnvKeypair` (forbidding disk keypairs in mainnet production without explicit opt-in), and added `KILL_SWITCH_FILE` + `SignerPolicy` allowlist validation.
2. **Unambiguous Caps & Env Contract (Audit §9–§10)**: Eliminated `0 = unlimited` dual semantics across `arb-config` and `arb-strategy::risk` (`UNLIMITED_CAP` = `u64::MAX` for explicit unbounded caps; Production Live may use it only after the live mode, signer, and explicit human-authorization gates pass, Canary remains capped, and `0` is never an unlimited sentinel). Added `CONFIG_DUMP`, `CONFIG_STRICT`, `CONFIG_PROFILE`, and `CONFIG_PATH`.
3. **Accounting & Oracle Layer (`arb-strategy::costs`, `arb-tx`, `apps/bot`)**:
   - Signature base fee computed from required signers + precompile signatures (`ed25519`/`secp256k1`/`secp256r1`) bounded by `MAX_LAMPORTS_PER_SIGNATURE`.
   - `PriceOracle` with freshness (`MAX_PRICE_AGE_MS`) and confidence (`MAX_PRICE_CONFIDENCE_BPS`) validation, frozen onto `PendingSubmission` at dispatch time, and **never** falling back to current config at reconciliation.
   - Measured CU two-pass simulation (`ComputeUnitLimitMode::Measured`) re-sealing and re-simulating before submission.
   - WAL-backed `SubmissionJournal` (v4 lifecycle stages) and `RealizedPnlLedger` (v2 zero-sum double-entry lines + expected-vs-actual deviation tracking).
4. **Continuity & Unification**:
   - Replaced `has_current_snapshot` with `FeedState` (`Live`, `Degraded`, `Rebuilding`, `Halted`) that triggers internal HTTP snapshot recovery on backpressure/uncertainty.
   - Unified HTTP JSON-RPC + v1 simulation in `arb_provider::PooledRpcTransport` (shared `ureq::Agent` connection pool, failover, cooldown policy) used by both `bot` and `scan_multi`.
   - Added `MultiSourceNormalizer` for Yellowstone gRPC + WS deduplication and stage latency metrics.
   - Kept existing `arb-*` crate names to preserve workspace stability per `AGENTS.md` #3 while layering modular boundaries inside them.

## Consequences
- Every finalized settlement is strictly zero-sum verified in both `Lamports` and `LoanTokenRaw` and reproducible from stored inputs.
- Live execution remains disabled by default (`APP_MODE=read-only`, `SIGNER_BACKEND=disabled`, `ENABLE_LIVE_SUBMIT=false`).
