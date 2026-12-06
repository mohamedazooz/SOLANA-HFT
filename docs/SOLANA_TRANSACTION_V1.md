# Solana Transaction Versions: V1 (4096B), V0+ALT & Legacy

## 1. Supported Formats (`crates/arb-tx`)
`crates/arb-tx` isolates Solana 4.x V1 crates (`solana-message-4`, `solana-transaction-4`, `solana-keypair-4`) and standard Solana 2.1 Legacy/V0 crates behind typed sealed structures (`TransactionFormat::{V1, V0, Legacy}`).

| Property | Transaction V1 (`SealedV1`) | Transaction V0 + ALT (`SealedV0`) | Legacy (`SealedV0`) |
|---|---|---|---|
| **Wire Limit** | `TX_V1_MAX_SIZE = 4_096` bytes (`SIMD-0296`) | `TX_LEGACY_V0_MAX_SIZE = 1_232` bytes | `TX_LEGACY_V0_MAX_SIZE = 1_232` bytes |
| **Address Limit** | `TX_V1_MAX_ADDRESSES = 64` inline keys (`SIMD-0385`) | Compressed via `AddressLookupTableAccount` | `TX_LEGACY_MAX_ACCOUNTS = 32` |
| **Compute Budget** | Inline `v1::TransactionConfig` (`priorityFee` in total lamports) | `ComputeBudgetInstruction` (`set_compute_unit_limit` + `set_compute_unit_price` micro-lamports/CU) | `ComputeBudgetInstruction` |
| **Wire Envelope** | `0x81 \| message \| signatures_tail` (base64 only) | `bincode` `VersionedTransaction` | `bincode` `VersionedTransaction` |

## 2. Transaction V1 Guarantees (`crates/arb-tx/src/lib.rs`)
1. **Mandatory Resource Limits (`V1Budget`):** Both `compute_unit_limit` (`1..=1_400_000`) and `loaded_accounts_data_size_limit` (`> 0`) must be explicit because unset v1 config fields budget zero on-chain. Optional `heap_size` is validated as a multiple of `1024` within `32 KiB..=256 KiB`.
2. **No `ComputeBudgetProgram` Instructions:** Rejected pre-compile because v1 treats `ComputeBudgetProgram` instructions as no-ops while charging fees via `TransactionConfig`.
3. **No Duplicate Static Keys:** Every instruction's account metas are checked before compile; duplicate static keys are rejected with a typed `TransactionError`.
4. **Priority & Tip Reconciliation:** Composed priority fee, base signature fees (including Ed25519/Secp256k1/Secp256r1 precompile signature fees), and Jito tip match `ArbPlan` / `MultiHopArbPlan` cost ledgers exactly.
5. **Deserialization & Ed25519 Roundtrip (`SealedV1::from_wire`):**
   - Validates `0x81` version byte, `<= 4096` total size, non-zero `num_signatures <= v1::MAX_SIGNATURES`, exact `1 + msg.size() == wire.len() - 64 * num_signatures`, `msg.validate()`, and `account_keys.len() <= 64`.
   - `DeserializedV1::to_wire()` re-emits canonical wire bytes and `verify_signatures()` verifies every tail Ed25519 signature over the serialized `0x81 | message` payload.

## 3. V0 + Address Lookup Tables & Automatic Format Selection (`crates/arb-tx/src/v0.rs`)
- **`seal_message_v0`:** Compiles `v0::Message::try_compile` with caller-provided `&[AddressLookupTableAccount]`, prepends `ComputeBudgetInstruction`s, enforces `priority_fee_lamports <= max_priority_fee_lamports`, and caps signed wire size at `1,232` bytes.
- **`seal_message_legacy`:** Compiles `LegacyMessage` within `1,232` bytes for backward compatibility.
- **`seal_auto`:** Selects `SealedTx::V1(SealedV1)` whenever unique accounts fit inside `TX_V1_MAX_ADDRESSES` (`64`), and automatically compiles `SealedTx::V0(SealedV0)` with `lookup_tables` when unique accounts exceed `64` (rejecting cleanly when >64 accounts are required and no `lookup_tables` are supplied).
- **Reconciliation Compatibility (`apps/bot/src/transaction_reconciliation.rs`):** Finalized balance reconciliation flattens static keys followed by `meta.loadedAddresses.writable` and `meta.loadedAddresses.readonly`, reconciling both V1 and V0+ALT transactions.
