# Transaction Composition

The transaction composer owns instruction ordering. Meteora adapter returns swap instructions; Kamino adapter returns borrow/repay instructions and accounts. Neither protocol adapter assembles the whole strategy.

Freeze instruction order, resolve instruction-index references, compile a Solana Transaction v1 message with explicit `TransactionConfig` (no Address Lookup Tables or Legacy/V0 fallback), validate metas/signers/writable flags/size/CU, and simulate the final V1 message. Any insertion or reordering requires rebuilding and revalidating all indexes.
