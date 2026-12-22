# Crate and module layout

**Status date:** 2026-12-08. Source of truth for names is the `[workspace].members` list in the root `Cargo.toml`. Paths that appear only in older docs are not crates.

## Recommendation

Keep the current `arb-*` crates and `apps/bot`. **recommended**.

Do not rename the workspace to the `hft-*` set drawn in [`../ARCHITECTURE.md`](../ARCHITECTURE.md) and proposed as ADR-0003 in [`../DECISIONS.md`](../DECISIONS.md). That rename is **rejected** as a near-term change. It would churn every path, and the behavior those proposed crates describe already lives in modules below. A later split needs its own accepted ADR under `docs/adr/` (the numbered files there are a different series from `docs/DECISIONS.md`).

Do not scaffold the crates named only in [`../02-workspace-and-crate-ownership.md`](../02-workspace-and-crate-ownership.md): `arb-quote`, `arb-routing`, `arb-optimizer`, `arb-simulation`, `arb-risk`, `arb-observability`, `arb-flashloan-interface`, `arb-flashloan-kamino`. **rejected**. Their jobs already have modules.

## Members that exist

| Crate | Path | Owns | Must not own |
| --- | --- | --- | --- |
| `arb-types` | `crates/arb-types` | IDs, amounts, slots, snapshots, provenance, `WriteVersion` newtype | DEX formulas, I/O |
| `arb-errors` | `crates/arb-errors` | Typed errors and rejection reasons | I/O |
| `arb-math` | `crates/arb-math` | Checked integer and fixed-point helpers, including the Kamino fee primitive used as shared arithmetic | Venue account layouts |
| `arb-config` | `crates/arb-config` | Parse and validate config, modes, signer backend, risk caps | RPC clients |
| `arb-provider` | `crates/arb-provider` | HTTP provider registry and `PooledRpcTransport` (`ureq`) | Protocol decode, quotes |
| `arb-ingestion` | `crates/arb-ingestion` | WebSocket PubSub (`data_feed.rs`), pipeline, dedup, Yellowstone **normalization** (`yellowstone.rs`) | Opening a Geyser socket (that is the bot feature), instruction build, submit |
| `arb-state` | `crates/arb-state` | `AccountStore`, coherence, `reconcile` | Submit, DEX math |
| `arb-protocol-interface` | `crates/arb-protocol-interface` | `ProtocolQuote`, flash-loan terms, `MultiDexRouter` | HTTP, WebSocket, venue formulas |
| `arb-meteora-dlmm` | `crates/arb-meteora-dlmm` | DLMM `lb_clmm` decode, PDAs, bins, bitmap, fees, quote, swap instructions. Pinned `commons` | HTTP, WebSocket, routing across venues |
| `arb-raydium` | `crates/arb-raydium` | CPMM and CLMM state, tick math, quotes, instructions | HTTP, WebSocket |
| `arb-damm-v2` | `crates/arb-damm-v2` | DAMM v2 state, fees, swap math | DLMM bin math, HTTP, WebSocket |
| `arb-kamino-klend` | `crates/arb-kamino-klend` | Reserve decode, flash borrow/repay, fee semantics. Pinned `klend-interface` | DEX quotes, HTTP, WebSocket |
| `arb-strategy` | `crates/arb-strategy` | Two-pool graph, optimizer, BAMOS, single-bin sizing, costs, risk gate, EV | Building wire transactions, opening sockets, reimplementing bin or tick formulas |
| `arb-tx` | `crates/arb-tx` | Instruction order, Transaction v1 seal, byte and signer checks, tip transfer. `v0.rs` exists in tree and is not the production envelope | DEX quote math, WebSocket |
| `arb-executor` | `crates/arb-executor` | Simulation-first `Executor`, Jito dispatcher (`ureq`), landing tracker, priority fee, metrics, `engine`, `loop_eval` | A second copy of DLMM or CLMM formulas |
| `bot` | `apps/bot` | Process, config loop, feed shards, lifecycle, scanner, journal, ledger, metrics server, optional Geyser worker | Protocol PDA math copied out of the adapters |

Binaries: `bot` (`apps/bot/src/main.rs`), `scan_multi` (`apps/bot/src/bin/scan_multi.rs`), `generate_loops` (`apps/bot/src/bin/generate_loops.rs`).

## Dependency direction (production deps, 2026-12-08)

Arrows mean “depends on”. Test-only deps are omitted. `arb-strategy` uses `commons` and `klend-interface` only as dev-dependencies in `tests/composition.rs`.

```text
arb-types, arb-errors, arb-math, arb-config
        ↑
arb-provider, arb-ingestion, arb-protocol-interface
        ↑
arb-state (ingestion), adapters (interface, math where needed)
        ↑
arb-strategy (interface, config, math)
        ↑
arb-tx (strategy, meteora adapter, kamino adapter, config)
        ↑
arb-executor (strategy, tx, state, ingestion, meteora, kamino, config)
        ↑
apps/bot (every workspace crate above, plus optional yellowstone-grpc)
```

Two edges are wider than the ideal layering:

| Edge | Status | Note |
| --- | --- | --- |
| `arb-tx` → `arb-meteora-dlmm` and `arb-kamino-klend` | **implemented** | Seal path can see concrete adapters. **recommended** later: tx should accept `Instruction` values and account metas from the caller so a new venue does not relink `arb-tx`. Not a rename |
| `arb-executor` → `arb-meteora-dlmm`, `arb-kamino-klend`, `arb-ingestion` | **implemented** | Engine and loop evaluation sit next to submit. `loop_eval.rs` calls `arb-strategy` for sizing and risk and does not reimplement bin math. **recommended** to keep DEX formulas out of this crate. Moving Jito HTTP into a new crate is **rejected** until an ADR shows a real caller split. The dispatcher is already the submit boundary |
| `arb-executor` uses `ureq` for Jito | **implemented** | ADR 0001’s sentence “keep all I/O in `apps/bot`” is stale for this dispatcher. Protocol crates remain free of HTTP. **recommended** to leave submit HTTP here rather than pretend `apps/bot` is the only socket |

`arb-raydium` does not depend on `arb-math`. CLMM integer helpers live under `crates/arb-raydium/src/clmm_math/`. That matches “the adapter owns the curve.” Sharing generic helpers with `arb-math` is optional cleanup, **future**, and not required for correctness.

## Rules that stay in force

From `AGENTS.md` and `arb-protocol-interface`’s crate docs:

1. Protocol crates do not open HTTP or WebSocket clients. **implemented** for `arb-meteora-dlmm`, `arb-raydium`, `arb-damm-v2`, `arb-kamino-klend`, and `arb-protocol-interface` (no `ureq` or `solana-client` in those `Cargo.toml` files).
2. The quote path does not reimplement DEX math outside the adapter and its pinned SDK. **implemented** as the contract. DLMM formulas stay in the protocol KB and `commons`, not in `arb-strategy`.
3. The optimizer does not build instructions. Sizing is `arb-strategy::optimizer`. Composition of the flash-loan transaction is `arb-tx`. **implemented**.
4. The executor does not calculate venue quotes. It simulates, gates, and submits. `loop_eval` is discovery orchestration over strategy outputs. **implemented**, with the module sitting in the executor crate on purpose so discovery does not need a signer.
5. Missing state, unknown fee inputs, unsupported token extensions, or a quote mismatch rejects. **implemented** as policy in the protocol interface.
6. No `f32` / `f64` in execution decisions. **implemented** as a workspace rule. Do not “simplify” a bin step with floats.
7. Live submission follows `ExecutionPolicy`: `Config::default` is `AppMode::Shadow` and `enable_live_submit=false`. The signer backend stays `Disabled`. Live submit requires explicit `APP_MODE`, `ENABLE_LIVE_SUBMIT=true`, an enabled signer, and `I_UNDERSTAND_LIVE_TRADING=1`. `CONFIG_PROFILE=shadow` keeps the flag off.

Ingestion is allowed to use `solana-client` because it is the ingest crate, not a protocol crate. **implemented** in `crates/arb-ingestion/src/data_feed.rs`.

## Where the work sits today versus a cleaner module map

No new crates. This is the target **inside** the members that exist.

| Concern | Current home | Ideal inside the same crates | Status |
| --- | --- | --- | --- |
| PubSub | `arb-ingestion/src/data_feed.rs` | Stay | **implemented** |
| Geyser normalize | `arb-ingestion/src/yellowstone.rs` | Stay. Socket stays in the bot | **implemented** |
| Geyser socket | `apps/bot/src/geyser_impl.rs`, feature `geyser` | Stay optional. Default build does not connect | **implemented** code, **future** production use |
| Feed shards and budgets | `apps/bot/src/feed.rs`, `lifecycle.rs` | Stay in the binary | **implemented** |
| Account store | `arb-state` | Stay | **implemented** |
| Venue math | adapter crates | Stay. Do not add `arb-quote` | **implemented** |
| Route, size, risk, costs | `arb-strategy/src/{graph,optimizer,bamos,single_bin,evaluation,risk,costs}.rs` | Stay | **implemented** |
| Discovery orchestration | `arb-executor/src/loop_eval.rs`, `engine.rs` | Stay, calling strategy and adapters | **implemented** |
| Wire format | `arb-tx` | Stay on v1 | **implemented** |
| Submit | `arb-executor` Jito dispatcher | Stay | **implemented** |
| Journal and ledger | `apps/bot/src/submission_journal.rs`, `realized_pnl_ledger.rs` | Stay in the process that owns the signer gate | **implemented** |
| Scanner | `apps/bot/src/scanner/scan_multi/` | Stay out of protocol crates | **implemented** |

## Layering agents

Execution bundle: [`../agents/layering-execution/README.md`](../agents/layering-execution/README.md). Cursor names: [`.cursor/agents/layering/README.md`](../../.cursor/agents/layering/README.md).

| Agent | Badge | May edit | Must not take over |
| --- | --- | --- | --- |
| `layering-ingest-state` | L1 | `arb-ingestion`, `arb-state`, `apps/bot/src/feed.rs`, `lifecycle.rs` | Geyser socket, pool loops, protocol crates |
| `layering-geyser-client` | L2 | `yellowstone_grpc.rs`, `geyser_impl.rs`, feature `geyser` | Turning gRPC into the approved production feed. WebSocket remains the production path. See [`../agents/layering-execution/BUILD-GEYSER.md`](../agents/layering-execution/BUILD-GEYSER.md) |
| `layering-pool-venue` | L3 | Pool bundles, loops, venue wiring in the bot and adapters it is handed | HTTP clients inside protocol crates |
| `layering-qa-ops` | L4 | CI, canary docs, verification | Live submit |

ADR 0004 (multi-source `write_version`) is L1’s merge policy and L2’s input. It is not a license for L2 to drop WebSocket. Phases in [`../agents/layering-execution/PLAN.md`](../agents/layering-execution/PLAN.md) still apply: accounting, fees, one RPC transport, optional multi-source merge, submit continuity, governance. Phase 4’s “gRPC primary” sentence follows ADR 0004’s operational intent. The production default remains WebSocket until a human says otherwise. **recommended** to read both sentences together so an agent does not delete the PubSub path.

## Documents that disagree with this layout

| Document | What it says | How to read it |
| --- | --- | --- |
| [`../02-workspace-and-crate-ownership.md`](../02-workspace-and-crate-ownership.md) | Lists crates that are not members | Historical target. A banner points here. Do not create those crates |
| [`../ARCHITECTURE.md`](../ARCHITECTURE.md) | C4 diagram of `hft-*` containers, including ALT on the tx box and Yellowstone as a context system | Proposal. Yellowstone is optional code. ALT on v1 is **rejected** |
| [`../DECISIONS.md`](../DECISIONS.md) ADR-0003 | Rename to `hft-*` in a later phase | Proposed in that file, not an `docs/adr/` acceptance. **rejected** as current work |
| [`../adr/0003-institutional-architecture.md`](../adr/0003-institutional-architecture.md) | Keep `arb-*` names and add modules | This is the accepted naming decision. **implemented** |
| [`../knowledge/dysnix/SOLANA_HFT_ARCHITECTURE.md`](../knowledge/dysnix/SOLANA_HFT_ARCHITECTURE.md) | Maps vendor stages onto these members | Follow the member list there. Vendor latency budgets are not SLOs |

## Bot modules (orientation)

`apps/bot/src` process and I/O: `main.rs`, `bot.rs`, `bootstrap.rs`, `cycle.rs`, `feed.rs`, `lifecycle.rs`, `transports.rs`, `rpc.rs`, `yellowstone_grpc.rs`, `geyser_impl.rs`.

Discovery: `universe.rs`, `pool_bundle.rs`, `router.rs`, `scanner/scan_multi/`.

Money and control: `submission_journal.rs`, `realized_pnl_ledger.rs`, `transaction_reconciliation.rs`, `oracle.rs`, `pending.rs`, `metrics_server.rs`, `audit.rs`, `telegram.rs`.

Protocol math does not belong in those files. If a scan path quotes, it should call the adapter.
