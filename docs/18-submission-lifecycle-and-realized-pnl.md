# Submission lifecycle and realized PnL — historical baseline

This document records the first durable-journal milestone. Its original list of unimplemented Phase D work has since been partially superseded by the implementation in [`19-finalized-transaction-reconciliation.md`](19-finalized-transaction-reconciliation.md).

The journal now persists the locally extracted Transaction V1 signature **before** network dispatch. Jito bundle correlation, finalized `getTransaction` retrieval, exact token/SOL balance reconciliation, and the signature-keyed realized-PnL ledger are also implemented in the follow-up revision.

The remaining production blockers are documented in `docs/19-finalized-transaction-reconciliation.md`: freshness-bounded loan-mint valuation for non-WSOL assets, Token-2022 differential fixtures, full Rust CI, official SDK parity, and a 24-hour mainnet shadow soak. The local JSON journals remain single-process files and live broadcast remains disabled.
