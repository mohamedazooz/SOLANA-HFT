# TRANSACTION_V1_AUDIT

## Format implemented
Solana Transaction **v1** (SIMD-0296 envelope, SIMD-0385 message/config),
distinct from Legacy and V0. `arb-tx/src/lib.rs`.

- Envelope: `0x81 | message | signatures(tail)`, `TX_V1_VERSION_BYTE = 0x81`.
- Caps: `TX_V1_MAX_SIZE = 4096` bytes, `TX_V1_MAX_ADDRESSES = 64` inline keys
  (SIMD-0596 would raise to 96 but has no feature gate; runtime rejects >64 today).
- No `ComputeBudgetProgram` instructions (no-ops on v1). The compute-unit limit,
  `loadedAccountsDataSizeLimit`, heap size and **priority fee (total lamports,
  not micro-lamports/CU)** live in the message `TransactionConfig`.
- No Address Lookup Tables in v1; all keys inline. Duplicate static addresses are
  rejected by sanitization; repeated references inside one instruction compile to
  one index (kLend remaining accounts rely on this — tested).
- Wire transport base64 (base58 stays capped at 1232).

## Capability handling (no silent downgrade)
- `seal_message_v1` validates budget (`compute_unit_limit ∈ 1..=1_400_000`,
  `loaded_accounts_data_size_limit > 0`, heap multiple of 1024 in 32..=256 KiB),
  address cap, and envelope size ≤ `constraints.max_message_size` (≤4096).
- `seal_auto` (`v0.rs`) selects V1 (≤64 keys) vs V0+ALT (>64 keys) vs Legacy;
  `MAX_SUPPORTED_TRANSACTION_VERSION = 1` is exported for RPC `maxSupportedTransactionVersion`.
- A transaction is never silently downgraded: format choice is explicit and
  size/account validated before signing.

## Size accounting
`size_bytes = 1 (version) + message.size() + num_signatures·64`. Checked against
`max_message_size` at seal and re-checked in `from_wire`. Account count validated
independently (`account_keys.len() > 64` ⇒ `TooManyAccounts`).

## Fees
- Network base fee = `(required_signers + precompile_signatures) · lamports_per_signature`
  (`estimate_signature_fee`, `signature_fee`), guarded by `max_lamports_per_signature`.
- Composed priority fee + network fee + tip reconcile **exactly** with
  `plan.cost_lamports`; any mismatch is a typed rejection.

## Signing & verification
`SealedV1::sign` uses `solana_transaction_4::VersionedTransaction::try_new`
(payer-first ordering enforced). `DeserializedV1::verify_signatures` verifies
each tail signature against the serialized `0x81|message` payload.

## Tests
`arb-tx/src/lib.rs` tests + `arb-tx/tests/compose.rs`: version byte, size cap,
zero-CU/zero-data/over-max-CU rejection, heap bounds, key dedup, priority-fee
cap, >4096 typed rejection, unsigned zeroed tail, cost-ledger reconciliation,
closing-leg repayment coverage, signature roundtrip.

## Runtime feature verification
The v1 path depends on the 4.x `solana-message`/`solana-transaction` crates
(pinned `4.6.0`/`4.3.0`). Mainnet v1 activation (SIMD-0385) must be confirmed on
the target cluster before live submission; until then `seal_auto` keeps V0+ALT as
the fallback. This is a deployment gate, not a code defect.