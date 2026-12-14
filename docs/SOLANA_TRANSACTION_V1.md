# Solana Transaction V1 Only

## Supported transaction format

`SOLANA-HFT` composes, seals, simulates, signs, submits, and reconciles Solana Transaction v1 only (`0x81`, SIMD-0296 / SIMD-0385).

There is no Legacy or V0 transaction builder, no `AddressLookupTableAccount` support, no `seal_auto` format selector, and no fallback to another message version. Non-V1 wire envelopes are rejected before network I/O and non-V1 finalized transaction responses are rejected during reconciliation.

## V1 envelope limits

| Property | Enforced value |
|---|---|
| Wire prefix | `0x81` |
| Maximum serialized envelope | 4,096 bytes |
| Maximum static addresses | 64 inline addresses |
| Address Lookup Tables | Not supported |
| Compute budget | Explicit `v1::TransactionConfig` |
| Priority fee | Total lamports in `TransactionConfig.priorityFee` |
| Transport encoding | Base64 |

Routes requiring more than 64 inline addresses or producing an envelope larger than 4,096 bytes fail closed. They are not re-encoded as V0 or Legacy.

## Resource and fee guarantees

1. `V1Budget` requires an explicit compute-unit limit in `1..=1_400_000` and a non-zero loaded-accounts-data-size limit.
2. `ComputeBudgetProgram` instructions are not appended. V1 resource limits and priority fee are represented in the message `TransactionConfig`.
3. Static message addresses are validated against the 64-address limit. ALT resolution is not part of the V1 compiler or execution path.
4. Base signature fees, priority fee, Jito tip, flash-loan costs, and DEX quote costs remain separate ledger components; any mismatch rejects composition.
5. `SealedV1::from_wire` validates the V1 prefix, envelope size, message structure, signature count, and address limit. `verify_signatures` verifies the Ed25519 signature tail.

## Jito routing

- V1 envelopes up to 1,232 bytes use the standard Block Engine `sendBundle` endpoint.
- V1 envelopes from 1,233 through 4,096 bytes use the separately configured and authenticated BAM DBI endpoint.
- Legacy, V0, unknown wire prefixes, empty envelopes, and envelopes above 4,096 bytes are rejected before network I/O.

## Finalized reconciliation

`transaction_reconciliation.rs` requires the V1 `message.transactionConfig` marker and uses the message's inline account keys. It does not append `meta.loadedAddresses` or interpret Legacy/V0 balance arrays. RPC read methods use `maxSupportedTransactionVersion: 1`; persisted fee fields that are not explicitly present remain unknown rather than being synthesized as zero.

## Acceptance tests

- V1 wire roundtrip and Ed25519 signature verification.
- Reject a non-V1 wire prefix at deserialization and Jito dispatch.
- Reject more than 64 inline addresses; do not fall back to ALT.
- Enforce the 4,096-byte V1 envelope limit.
- Reject finalized transaction metadata without `message.transactionConfig`.
- Reconcile V1 fee, CU, Jito tip, ATA rent, and wallet-wide token balance deltas.
