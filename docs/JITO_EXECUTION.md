# Jito Bundle Execution & Dispatcher Architecture

## 1. Dual-Route Size-Aware Dispatch (`crates/arb-executor`)
`JitoBundleDispatcher` supports two distinct JSON-RPC submission paths gated strictly by wire transaction byte length (`classify_bundle_wire`):

- **Block Engine Route (`<= 1,232` bytes per transaction):**
  Submits to `block_engine_url` (`sendBundle` JSON-RPC with `"encoding": "base64"`) and automatically fails over through `fallback_block_engine_urls` on transport/HTTP/RPC error.
- **BAM DBI Route (`> 1,232` and `<= 4,096` bytes for V1 transactions `0x81`) — implementation-specific, operator-confirmed contract:**
  If ANY transaction in a bundle is V1 and exceeds `1,232` bytes, `JitoBundleDispatcher` routes the entire bundle exclusively to the configured `JitoDbiEndpoint` with the `x-jito-auth` header (`JITO_DBI_URL` + `JITO_DBI_UUID`).
  - Missing DBI configuration on a `> 1,232`B V1 wire fails fast before any network call.
  - Legacy / V0 wires exceeding `1,232`B or V1 wires exceeding `4,096`B are rejected pre-I/O.
  - **Audit note (2026-12-22):** Jito public docs confirm bundle max 5 / atomic / `sendBundle` + tip-account methods and 1232-byte packet constraints in general Solana/Jito contexts, but this DBI endpoint contract is not described on the fetched public Jito docs page (`https://docs.jito.wtf/lowlatencytxnsend/`). Keep this route only when the operator's Jito integration contract requires it.

## 2. Multi-Transaction Bundles & Jito RPC Methods
- **`MAX_JITO_BUNDLE_TXS = 5`:** `JitoBundleDispatcher::dispatch_bundle(&self, txs_b64: &[&str])` enforces `1..=5` transactions per bundle and validates base64 decoding + packet size limits for every transaction before issuing HTTP I/O.
- **`get_tip_accounts()`:** Calls `getTipAccounts` across `block_engine_url` and `fallback_block_engine_urls`, parsing returned tip pubkeys.
- **`get_bundle_statuses(bundle_ids)` / `get_inflight_bundle_statuses(bundle_ids)`:** Queries Jito bundle status RPCs (capping requests to `MAX_JITO_BUNDLE_TXS = 5` IDs) and decodes `JitoBundleStatus { bundle_id, confirmation_status, slot, err, transactions }`.
- **Single-Tx Compatibility (`BundleDispatcher`):** `dispatch(&self, tx_b64)` delegates to `dispatch_bundle(&[tx_b64])`.

## 3. Tip Enforcement, Journaling & Endpoint Redaction
- **Minimum Tip Guard (`MIN_BUNDLE_TIP_LAMPORTS = 1_000`):** Non-zero tips below `1,000` lamports are rejected at transaction composition (`crates/arb-tx`), because Jito auctions ignore sub-1,000-lamport tips.
- **Durable Pre-Dispatch Journal (`SubmissionIntentSink`):** When dispatch routing uses Jito, `Engine` extracts the exact first Ed25519 signature (`signature_from_wire`) and records `before_dispatch(sig)` on disk before sending the bundle over HTTP, then records `after_bundle_dispatch(sig, bundle_id)`.
- **URL Secret Redaction (`redacted_endpoint`):** Query tokens, auth fragments, and userinfo are stripped from error messages before logging.
- **Landing Confirmation:** `received` bundle IDs never count as landed profit; finalized confirmation and SOL/token balance deltas are verified asynchronously via `LandingTracker` and `apps/bot/src/transaction_reconciliation.rs`.
