# Submission lifecycle, durable recovery, and realized PnL

## Implemented in this follow-up

- Every direct signature / Jito bundle ID is written to `HFT_SUBMISSION_JOURNAL` before it enters the in-memory polling queue. Default: `data/submission-journal.json`.
- The journal uses versioned JSON snapshots, write-to-temp + `sync_all` + rename, and fails closed on malformed/unknown versions or inconsistent indexes. It does not silently reset state.
- Pending entries are restored on process startup. Duplicate insertion and finality transitions are idempotent.
- Finalized entries remain in the journal with their original fee/cost/quote metadata and a terminal state, awaiting transaction-level reconciliation. The journal is bounded at 100,000 total records and fails closed at capacity rather than discarding unresolved accounting evidence. The journal is a single-process local durability mechanism, not a multi-host consensus store.
- Direct RPC status is terminal only at `finalized`. A `confirmed` status remains pending. A pending/not-found submission is never converted to a loss solely because 90 seconds elapsed.
- A finalized/landed status updates landing statistics only. The quote's expected net profit is diagnostic metadata and is not credited to the realized-PnL ledger.

## Explicitly not claimed complete

The journal is the durable submission/recovery layer, not the final accounting ledger. This patch does **not** yet:

1. Resolve each Jito bundle ID to its transaction signature(s) and persist the correlation.
2. Fetch `getTransaction` at `finalized` and validate the transaction's message/signature against the submitted V1 wire payload.
3. Reconcile pre/post token balances for the exact loan-mint ATA (including Token-2022 transfer-fee semantics) and pre/post SOL balances.
4. Attribute `meta.fee`, Jito tip transfer, ATA rent, and any other SOL movements without mixing unrelated wallet activity.
5. Persist an immutable realized-PnL event keyed by transaction signature and use it to update the daily risk ledger after exact reconciliation.

Until those steps exist, no expected profit or estimated failure cost is booked as realized PnL. The risk ledger remains conservative/incomplete for realized outcomes; do not use it as a substitute for transaction accounting.

## Journal operations

| Operation | Durable behavior | Restart behavior |
|---|---|---|
| Submission accepted | Insert pending record before polling | Restored as pending |
| Duplicate submission key | No second record | Existing state retained |
| Finalized success/failure | Persist terminal state and retain full record | Not re-polled; retained for balance reconciliation |
| RPC error / not found / confirmed | Keep awaiting-finality record | Retried after restart |
| Corrupt journal / unsupported version | Startup error | Operator must preserve and inspect the file; no reset |

## Operational requirements

- Keep `ARB_LIVE=0` and `DRY_RUN=true` while validating the journal and reconciliation path.
- Back up the journal with the bot's operational state; do not place it in an ephemeral container filesystem.
- Configure one bot process per journal path. This file format does not provide cross-process locking.
- Export/archive terminal records after transaction reconciliation is implemented; until then the 100,000-record cap intentionally stops new journaling instead of losing evidence.
- Treat a full disk, permission error, or failed journal sync as a submission-path failure; do not bypass persistence.

## Phase E verification gates

Before any production-readiness claim, CI must run `cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace --all-targets`. Add differential golden vectors against pinned official Meteora DLMM / DAMM v2 and Raydium CPMM / CLMM SDK or program-source revisions, with IDL/source hashes recorded. Add exhaustive small-domain optimizer-vs-brute-force tests, fee-rounding/Token-2022 properties, bundle-signature correlation tests, finalized `getTransaction` fixtures, and wallet-activity attribution tests.

A 24-hour mainnet shadow soak is a separate operational gate. It is not replaced by unit tests or a successful compile. Live broadcast remains disabled until all accounting, transport, and operator-canary gates are explicitly passed.
