# Follow-up implementation report — durable submission lifecycle

## Scope

This archive carries forward the merged Phase A/B/C work and the post-merge AMM classification / sizing corrections, then adds a conservative first implementation of Phase D's submission lifecycle.

## Changes made

1. Added `apps/bot/src/submission_journal.rs`:
   - versioned JSON journal;
   - temp-file write, `sync_all`, atomic rename;
   - startup recovery of pending signatures and bundle IDs;
   - duplicate insertion protection;
   - idempotent finality transitions while retaining the complete record for future reconciliation;
   - fail-closed behavior for corrupt, inconsistent, or unsupported journal files;
   - hard 100,000-record capacity limit; new submissions fail closed at capacity.
2. Integrated the journal into `apps/bot/src/main.rs`:
   - `HFT_SUBMISSION_JOURNAL` path override; default `data/submission-journal.json`;
   - persist before adding a new submission to the in-memory polling queue;
   - restore pending submissions at startup;
   - retain unresolved/not-found submissions beyond 90 seconds instead of inventing a loss;
   - require finalized status for direct-RPC terminal success/failure;
   - keep Jito bundle IDs unresolved until bundle-to-signature correlation exists;
   - stop booking quote-estimated profit or plan-estimated costs as realized PnL.
3. Added `docs/18-submission-lifecycle-and-realized-pnl.md` and updated README / inventory.

## Important boundary: Phase D is not fully closed

This follow-up intentionally does not claim that realized PnL accounting is complete. Still required:

- Jito bundle ID → transaction signature correlation;
- finalized `getTransaction` fetch and transaction identity validation;
- exact pre/post loan-mint ATA balance reconciliation;
- exact SOL fee, tip, and rent attribution without counting unrelated wallet activity;
- immutable realized-PnL ledger and idempotent risk-ledger integration.

Until those are implemented, the system records landing outcomes but does not credit realized trading PnL. The expected quote PnL remains diagnostic only.

## Phase E status

The Phase E test and soak gates are documented but not executed here. This environment does not have `cargo`, `rustc`, or `rustfmt`, so no Rust compile, formatting, clippy, unit/integration test, differential SDK, or 24-hour shadow-soak success is claimed.

## Static validation performed

- `git diff --check`: passed.
- All workspace `Cargo.toml` files parsed with Python `tomllib`: passed.
- ZIP archive integrity: checked during packaging.
- Rust build/test validation: **not run** (toolchain unavailable).

## Safety posture

Keep `ARB_LIVE=0` and `DRY_RUN=true`. Do not treat this archive as production-ready or enable live broadcast based on the journal implementation alone. Run the full Phase E CI matrix and complete the remaining Phase D accounting gates first.
