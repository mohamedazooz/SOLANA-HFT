# Follow-up implementation report — Phase D finalized transaction accounting

## Scope

This archive carries forward the already merged Phase A/B/C work, the post-merge AMM classification and optimizer corrections, the durable submission journal, and the additional Phase D transaction reconciliation implementation described below.

## Implemented

1. **Pre-dispatch durable intent**
   - The executor derives the first signature from the exact signed Transaction V1 wire bytes.
   - A synchronous journal hook persists that signature before direct RPC submission or Jito bundle dispatch.
   - A failed journal write blocks network dispatch. A failed send response leaves the durable intent available for polling/recovery.
   - The rolling trade-rate counter is incremented before dispatch and reconstructed from recent durable intent timestamps after restart.
   - The bot re-loads unqueued durable intents while running, not only at process startup.
2. **Jito bundle correlation**
   - Bundle IDs are persisted after dispatch.
   - `getBundleStatuses.transactions` must contain exactly one signature matching the locally extracted signature for the current one-transaction bundle architecture.
   - The Jito lookup is limited to one request per poll tick; direct signature status is the finality authority.
3. **Finalized transaction retrieval**
   - `getSignatureStatuses` with transaction-history search is polled until `finalized`.
   - `getTransaction` is fetched with `commitment=finalized`, `encoding=jsonParsed`, and `maxSupportedTransactionVersion=1`.
   - The returned signature must match the exact submitted signature.
4. **Actual balance and fee reconciliation**
   - The exact loan ATA/mint/wallet pre/post raw token balances are compared without floating-point UI amounts.
   - Actual `meta.fee` and parsed configured Jito tip transfers are attributed.
   - The wallet's lamport delta must be fully explained by fee, tip, and all wallet-owned token-account lamport movements (including ATA rent); unexplained transfers fail closed.
   - Failed finalized transactions book only the actual fee after confirming all other lamport balances are unchanged.
   - Positive token PnL conversion rounds down; negative conversion rounds away from zero.
5. **Idempotent realized-PnL ledger**
   - `HFT_REALIZED_PNL_LEDGER` (default `data/realized-pnl-ledger.json`) stores signature-keyed realized PnL records.
   - Conflicting duplicates fail closed; identical duplicates are idempotent.
   - The realized ledger is persisted before the journal marks a submission reconciled. Current-UTC-day records are replayed into the risk ledger after restart.
   - Journal and ledger writes stage a cloned state, sync the temporary file, atomically rename, and only then commit in-memory state.
6. **Crash recovery**
   - If the process exits after dispatch but before the cycle report is handled, the signature intent remains durable and is picked up by polling.
   - If context enrichment did not complete, the bot attempts to infer the loan mint/ATA by matching configured loan ATAs against finalized transaction account keys; ambiguous results fail closed.

## Explicit remaining blockers

- The configured `raw_per_lamport` valuation is not independently freshness-bounded by an oracle in this patch. For non-WSOL loan assets, realized lamport PnL is only as accurate as that configured ratio. A dynamic slot/time-bounded valuation source is required before production use.
- Token-2022 withheld transfer-fee extension amounts are not separately surfaced. The reconciler uses spendable token-account `amount`; Token-2022 differential fixtures and adapter-specific support gates remain required.
- The reconciler intentionally supports the current single-transaction-per-bundle executor. A bundle containing multiple transaction signatures is rejected for settlement.
- JSON journal files are single-process local durability files, not multi-host consensus storage. Each update rewrites and syncs a bounded snapshot; benchmark or replace with append-only / SQLite WAL before live use. Use one process per path, persistent storage, backups, and disk monitoring.
- Missing `blockTime`, missing/ambiguous account metadata, unparsed tip transfers, or unexplained wallet movements leave the record pending; there is no quote-estimate fallback.

## Verification status

Static checks available in this environment: Cargo manifest parsing, source inventory checks, diff whitespace checks, and ZIP integrity checks. `cargo`, `rustc`, and `rustfmt` are not installed here, so no Rust compilation, Clippy, unit/integration test, differential SDK test, or 24-hour soak success is claimed.

## Safety posture

The bot's existing live-submit guard remains in place. Keep `ARB_LIVE=0` and `DRY_RUN=true`. This archive is not a live-trading authorization or a production-readiness approval.


## Phase E hot-path optimization extension

See `PHASE-E-IMPLEMENTATION-REPORT.md` and
`docs/20-phase-e-performance-engineering.md`. The optimizer now returns its
winning cached plan rather than re-quoting it, dynamic tip changes reprice the
external fee ledger without re-quoting both pools, and optimizer latency is
surfaced in cycle logs. These are source-level changes only in this archive;
Rust compilation and runtime benchmarks remain pending.
