# System Architecture

Pipeline:
Provider streams → normalized account updates → state store → coherent snapshot → protocol adapters → quote engine → route builder → amount optimizer → flash-loan composer → transaction compiler → simulation → risk gate → executor → reconciliation.

Crate boundaries:
- Foundation: types, errors, math, config.
- Data: provider, ingestion, state.
- Protocol: Meteora DLMM/DAMM adapters, Raydium CPMM/CLMM adapters, owner-based MultiDexRouter, flash-loan interface and Kamino adapter.
- Strategy: quote, routing, optimizer.
- Execution: transaction, simulation, risk, executor.
- Operations: observability and apps.

Only ingestion owns external streams. State owns canonical account snapshots. Protocol adapters consume immutable snapshots and return deterministic quotes/instructions. The executor accepts only a risk-approved transaction object.
