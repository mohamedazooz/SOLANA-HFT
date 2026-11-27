# Transaction Composition

The transaction composer owns instruction ordering. Meteora adapter returns swap instructions; Kamino adapter returns borrow/repay instructions and accounts. Neither protocol adapter assembles the whole strategy.

Freeze instruction order, resolve instruction-index references, compile legacy/v0 message and ALTs, validate metas/signers/writable flags/size/CU, and simulate the final message. Any insertion or reordering requires rebuilding and revalidating all indexes.
