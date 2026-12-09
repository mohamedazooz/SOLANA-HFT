# System Architecture

> **Newer specs:** C4 Mermaid model → [`ARCHITECTURE.md`](ARCHITECTURE.md). Code-mapped runtime/hot path → [`audit/RUNTIME_ARCHITECTURE.md`](audit/RUNTIME_ARCHITECTURE.md). Full index → [`DOCUMENTATION.md`](DOCUMENTATION.md).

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


## Raydium CLMM bitmap extension lifecycle

Raydium CLMM account discovery is two-phase: bootstrap decodes PoolState and derives the `pool_tick_array_bitmap_extension` PDA; if directional bitmap traversal reaches the extension range before its snapshot is present, discovery returns that PDA as optional so the existing batched RPC fetch can load it. Discovery then repeats against the enriched snapshot. Tick-array PDA keys are cross-checked per key against the bootstrap view: a derived tick-array key is required iff its account snapshot is already present in the bootstrap, otherwise it is returned optional so the fetcher can load it. Extension owner, discriminator, embedded pool ID and slot coherence are mandatory; missing data is never synthesized. The default-bitmap cursor must be advanced to its boundary before extension traversal. See [Raydium CLMM bitmap extension integration](22-raydium-clmm-bitmap-extension.md).
