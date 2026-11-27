# Review Checklist

- Scope stays within assigned crate.
- Protocol assumptions cite pinned official source.
- Account owner/discriminator/layout/version are checked.
- Raw units, decimals and rounding are correct.
- Arithmetic is checked; no floating point in financial paths.
- Fees are explicit and counted once.
- Quote uses coherent snapshot and records provenance.
- Required BinArrays/Token-2022 accounts are complete.
- No protocol crate opens its own feed/RPC connection.
- Errors reject safely and tests are deterministic.
- Fixtures record provenance; logs contain no secrets.
- Docs, ADRs and lockfile are updated.
