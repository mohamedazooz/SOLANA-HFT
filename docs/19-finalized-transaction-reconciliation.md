# Phase D — finalized transaction correlation and realized PnL

## Implemented in this follow-up

### 1. Durable pre-dispatch intent

- `Executor` extracts the first signer signature from the exact signed Transaction V1 wire bytes.
- `SubmissionIntentSink::before_dispatch` synchronously persists that signature before either direct RPC submission or Jito dispatch. A journal write/sync failure aborts dispatch.
- If the send call times out or the process exits before the engine returns its cycle report, `poll_pending` reloads durable intents and continues polling them.
- Jito bundle ID and the submission-time tip-account allowlist are persisted after `sendBundle` returns / before dispatch respectively. A failed bundle-ID write does not erase the already durable transaction signature.
- The post-cycle report enriches the intent with wallet, loan mint, ATA, quote metadata, and configured valuation. If the process died before enrichment, recovery matches configured loan ATAs against the finalized transaction's account keys; ambiguous matches fail closed.

### 2. Bundle-to-signature correlation

- The signature is derived locally from the signed V1 bytes before dispatch, not guessed from a bundle ID.
- `getBundleStatuses` is queried at most once per pending bundle. When Jito returns its transaction list, this single-transaction executor requires exactly one signature and requires it to match the locally extracted signature. A missing/aged-out response does not block direct signature finality polling.
- If the Jito status record has aged out, the persisted local signature remains usable for direct RPC finality checks. A legacy bundle-only journal record without a correlated signature remains unresolved rather than being treated as a loss.

### 3. Finality and transaction fetch

- `getSignatureStatuses` uses `searchTransactionHistory=true`; only `confirmationStatus=finalized` is terminal.
- `getTransaction` is then fetched with `commitment=finalized`, `encoding=jsonParsed`, and `maxSupportedTransactionVersion=1`.
- The returned transaction must contain the exact expected signature and complete metadata. Null/missing transaction data is retried; it is never converted into PnL.

### 4. Balance and fee reconciliation

For successful transactions the reconciler:

- Reads raw integer `preTokenBalances` / `postTokenBalances` for the exact loan ATA, mint, and wallet owner.
- Computes the spendable loan-token delta from raw `amount` strings; no `uiAmount` floating-point values are used.
- Reads `meta.fee` as the actual network + priority fee charged.
- Parses System Program transfers from the wallet to configured Jito tip accounts and verifies the destination tip-account lamport delta.
- Sums lamport changes for all wallet-owned token accounts (including ATA rent movements), then proves the wallet balance identity:

  `wallet_delta + meta.fee + jito_tip + wallet_token_account_lamport_delta == 0`

- Any unexplained wallet SOL movement, unparsed tip, missing token-balance data, signature mismatch, or inconsistent account index fails closed. This prevents unrelated wallet transfers from being silently counted as arbitrage PnL.

For finalized failed transactions, all non-fee-payer lamport balances must be unchanged and the fee-payer delta must equal `-meta.fee`; realized PnL is the actual fee loss, with no tip or token delta credited.

The realized lamport result is:

`(loan_token_delta_raw * valuation_den / valuation_num, rounded conservatively) - meta.fee - verified_jito_tip`

Positive token PnL rounds down (floor); negative token PnL rounds its magnitude up (away from zero), i.e. the token-PnL magnitude is rounded up before subtraction.

The loan-token delta already reflects flash-loan repayment, DEX fees, and spendable token transfer effects. ATA rent is treated as a recoverable balance movement, not automatically as an expense.

### 5. Idempotent realized ledger and risk recovery

- `data/realized-pnl-ledger.json` (override: `HFT_REALIZED_PNL_LEDGER`) stores records keyed by transaction signature.
- Conflicting duplicate signature records fail closed; identical duplicates are idempotent.
- Ledger persistence is staged to a new snapshot, synced, and atomically renamed before in-memory state is committed.
- The durable ledger is written before the submission journal is marked reconciled. On restart, today's UTC records are replayed into `RiskLedger`; a crash between the two writes therefore does not double count PnL.
- The pre-dispatch observer records the submission attempt in the rolling trade-rate ledger after the intent is synced and before network dispatch. Recent submission timestamps are replayed from the journal after restart; ambiguous send outcomes are counted conservatively as attempts.
- Journal transitions are also staged before persistence so a failed disk write does not leave an in-memory terminal state that can no longer be retried.

## Safety boundaries and remaining work

- Live broadcast remains explicitly blocked in `main.rs`; keep `ARB_LIVE=0` and `DRY_RUN=true`.
- This executor submits exactly one V1 transaction per Jito bundle. The reconciler deliberately rejects a bundle whose returned transaction list contains anything other than exactly one signature.
- The conversion `raw_per_lamport` is currently supplied by `StrategyConfig`. This patch does not independently refresh or freshness-bound a market valuation oracle. For non-WSOL loan mints, realized lamport PnL and the daily lamport risk ledger are only as reliable as that configured ratio. A dynamic, slot/time-bounded valuation source is still required before production use.
- Token-2022 token `amount` is treated as spendable balance; this code does not separately report withheld transfer-fee extension amounts. Differential fixtures must cover Token-2022 mints before enabling them in live routes.
- If `blockTime` is null, account-key matching is ambiguous, RPC metadata is incomplete, or wallet balance movements cannot be fully explained, reconciliation remains pending. There is no estimated-PnL fallback.
- The JSON journals are single-process local durability files, not multi-host consensus storage. Each state transition rewrites the bounded snapshot and synchronously flushes it; this is correctness-oriented, not a low-latency HFT storage engine. Before live use, replace or benchmark this layer against an append-only WAL / SQLite WAL design with unique signature keys and `synchronous=FULL`. Use one process per journal path, persistent storage, backups, and disk-space monitoring.
- A legacy version-2 bundle-only record without a persisted transaction signature may remain unresolved if Jito's bundle-status record has aged out. Do not guess a signature; operator-assisted recovery is required.
- A send can be accepted by a remote endpoint while its response is lost; the pre-dispatch signature intent protects this case. It does not authorize blind resubmission of the same signature.

## Verification gates still required

Run on a Rust 1.82+ toolchain and the pinned dependency graph:

1. `cargo fmt --check`
2. `cargo check --workspace --all-targets`
3. `cargo clippy --workspace --all-targets -- -D warnings`
4. `cargo test --workspace --all-targets`
5. Golden differential tests against pinned official SDK/program-source versions for DLMM, DAMM v2, Raydium CPMM, and Raydium CLMM.
6. Mainnet shadow soak for at least 24 hours with no live broadcast.

This archive was edited and statically inspected in an environment without `cargo`, `rustc`, or `rustfmt`; no Rust compilation or test success is claimed.
