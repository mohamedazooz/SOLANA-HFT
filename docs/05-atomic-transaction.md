# Atomic Transaction Construction (Transaction v1 — SIMD-0296 / SIMD-0385)

Every transaction this bot composes, seals, signs and submits is a **Transaction v1** (`0x81` envelope). v0 (`VersionedTransaction`) and Address Lookup Tables are not used anywhere in the submission path.

Target logical sequence (see `arb_tx::compose_flash_arb`, which enforces this order):
`[optional Jito tip transfer] → Kamino flash borrow → swap leg 1 → swap leg 2 → Kamino flash repay`.

## Envelope rules

- The v1 wire envelope is the message bytes prefixed with `0x81` followed by the signature list at the tail. `solana-message` 4.x `VersionedMessage::serialize()` **already emits the `0x81` prefix** for V1 messages; callers must never prepend it a second time (`arb_tx::SealedV1::message_bytes` returns the complete, correctly prefixed message).
- Maximum envelope size: **4,096 bytes** (`TX_V1_MAX_SIZE`). `SealedV1::size_bytes` is checked at seal time; exceeding it is a typed error.
- Maximum static address list: **64 keys** (`TX_V1_MAX_ADDRESSES`), enforced by `Message::validate()`.
- Account deduplication: v1 rejects duplicate entries in the **static address list**. The compiler dedupes via a `BTreeMap`, so repeated references to the *same* address inside one instruction's metas are legal and compile to a single index (the Kamino kLend borrow instruction legitimately repeats the klend program id in remaining accounts). There is no per-instruction duplicate rejection in this codebase — that would break every real kLend borrow.
- Serialization on the wire for RPC/bundles: **base64 only** (never base58). All RPC methods that take a transaction (`simulateTransaction`, `sendTransaction`, `getTransaction`, `getBlock`) pass `maxSupportedTransactionVersion: 1` (`arb_tx::MAX_SUPPORTED_TRANSACTION_VERSION`).

## Compute budget and priority fees

No `ComputeBudgetProgram` instructions are ever appended. The v1 message config fields carry:
- `computeUnitLimit` (`V1Budget::compute_unit_limit`)
- `loadedAccountsDataSizeLimit` (`V1Budget::loaded_accounts_data_size_limit`)
- `priorityFeeLamports` (`V1Budget::priority_fee_lamports`) — this is a **total in lamports**, not micro-lamports per CU. The engine computes `ceil(compute_unit_price × compute_unit_limit / 1e6)` and caps it at `risk.max_priority_fee_lamports`.
- optional `heapSize` when the default 32 KiB heap is insufficient.

## Submission

- Simulation uses `simulateTransaction` on the unsigned wire envelope (`SealedV1::unsigned_wire_base64()`) with `sigVerify: false`, `replaceRecentBlockhash: true`, `encoding: "base64"` — the sealed message is never modified and no signing material is needed.
- Live submission is **disabled by default** (`ENABLE_LIVE_SUBMIT=false`); a local simulation must report positive net profit before any broadcast, and every submission passes the executor's risk gate first.
- Jito bundles: when `JITO_BUNDLE_ENABLED=true`, the executor routes live submissions through the block-engine `sendBundle` JSON-RPC with the signed base64 envelope. The trailing tip transfer instruction is only economically meaningful inside a bundle — a plain RPC submission ignores trailing tips. `received` does not imply `landed`; poll `getBundleStatuses` (or `getInflightBundleStatuses`).
- Jito enforces a **minimum bundle tip of 1,000 lamports** (`MIN_BUNDLE_TIP_LAMPORTS`); the block-engine auction ignores smaller tips entirely, so the composer rejects them and the engine rounds a positive dynamic tip up to the minimum before pricing. If `risk.max_tip_lamports` cannot fund the minimum, the tip is dropped rather than paid into a void.
- Compute limits have **no defaults in v1**: an unset `computeUnitLimit` budgets zero units and the transaction fails immediately. Both `computeUnitLimit` and `loadedAccountsDataSizeLimit` must be set explicitly — `V1Budget::validate()` enforces this at seal time. The recommended refinement is sizing both from a prior `simulateTransaction` (`unitsConsumed`, `loadedAccountsData`) instead of a static config guess.
- Account limit: 64 static addresses today. SIMD-0596 (raising it to 96) is still a **draft** with no feature gate; transactions above 64 accounts are rejected by the runtime.

## Signing checklist (before sealing)

- borrow/repay pairing and index semantics verified against the pinned Kamino KLend source/IDL
- account metas, signer and writable flags validated
- serialized size, static address count, loaded data and CU within v1 limits
- token accounts/mints/programs validated
- final sealed message simulated over the transports above
- risk gates passed (`NetProfit = AmountOut − principal − flash fee − DEX fees − priority fee − tip > MinProfitThresholdLamports`).

A Solana transaction commits its state changes atomically or rolls them back; failed transactions can still incur fees. Separate transactions or bundles are not equivalent to one atomic transaction.
