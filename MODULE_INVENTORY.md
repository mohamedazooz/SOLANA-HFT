# Module Inventory and Ownership Map

Verified against source in this session. LOC = src lines per crate.

## Layer 0 — Primitives

| Crate | LOC | Responsibility | May depend on |
|-------|-----|----------------|---------------|
| `arb-types` | 549 | Core value types: `SwapForY`, `TokenPair`, slot types, shared enums | — |
| `arb-errors` | 268 | Typed error catalog (`MathError`, `ArbError`, …), single source for all failure reasons | arb-types |
| `arb-math` | 529 | Checked integer/fixed-point primitives: 256-bit `mul_div_floor/ceil`, SF60 (2^60) fixed point, KLend `Fraction`-exact rounding (ties-away), no floats | arb-errors |

## Layer 1 — Configuration & Transport

| Crate | LOC | Responsibility |
|-------|-----|----------------|
| `arb-config` | 4,060 | Strict env governance: `Config` load/validate, cluster endpoint isolation (devnet vs mainnet), profile/canary ceilings, live-submit authorization gates (`I_UNDERSTAND_LIVE_TRADING`, `SignerBackend`), `CONFIG_STRICT`/`CONFIG_DUMP` |
| `arb-provider` | 929 | HTTP RPC transport + `PooledRpcTransport`, rate-limit handling. No protocol knowledge |

## Layer 2 — Market data & state

| Crate | LOC | Responsibility |
|-------|-----|----------------|
| `arb-ingestion` | 1,947 | WebSocket accountSubscribe fan-out (sharded), Yellowstone gRPC config/normalizer (opt-in `geyser` feature), feed health state machine (Live/Degraded/Rebuilding/Halted) |
| `arb-state` | 850 | `AccountStore` (write-versioned), snapshot coherence, `reconcile` (local-vs-remote divergence report; identical-state-at-newer-slot suppression added in `9dc6ceb`) |

## Layer 3 — Protocol adapters (no I/O)

| Crate | LOC | Responsibility | Authoritative source used |
|-------|-----|----------------|---------------------------|
| `arb-protocol-interface` | 879 | `DexAdapter` trait, `DiscoveredKeys` (required/optional), quote types, `DepthProfile`/`DepthBoundary` | — |
| `arb-meteora-dlmm` | 1,457 | DLMM state decode, bin-array discovery, exact-in quote via **official `commons` SDK primitives** (`get_price_from_id`, bin traversal), swap instruction build, dynamic fee | `MeteoraAg/dlmm-sdk` @ `1532e540` |
| `arb-damm-v2` | 2,956 | DAMM v2 (cp-amm) decode + exact quotes + instructions | Meteora cp-amm program |
| `arb-meteora-damm-v1` | 1,353 | DAMM v1 (legacy Dynamic AMM) Pool/Vault decode, constant-product exact-in quotes (pinned `dynamic-amm-quote` port), swap instruction build; Stable-curve and partner-fee pools reject fail-closed | `MeteoraAg/damm-v1-sdk` @ `5386170f` |
| `arb-meteora-dlmm-pro` | 3,240 | DLMM Pro (tick-based) Pool/TickArray/BitmapExtension decode, tick-walk exact-in quotes with dynamic fees + in-tick limit orders (pinned `dlmm-pro-commons` port), 17-account swap with remaining tick arrays; transfer-hook mints and partial-consumption quotes reject fail-closed | `MeteoraAg/dlmm-pro-sdk` @ `908b1d8` |
| `arb-raydium` | 7,143 | CPMM (cp-swap) and CLMM (AMM v3) pure-math ports, tick-array/bitmap-extension traversal, instructions | raydium-io repos |
| `arb-raydium-amm-v4` | 885 | Raydium AMM v4 (legacy 675kPX9) AmmInfo decode, constant-product exact-in quotes (pinned processor/math port: ceil swap fee, PnL-net reserves), SwapBaseInV2 builder | `raydium-io/raydium-amm` master |
| `arb-raydium-stable` | 1,170 | Raydium Stable AMM (5quBtoiQ) AmmInfo/ModelDataInfo decode, lookup-table exact-in quotes (official SDK calculator port; `UNVERIFIED_INTEGER` pending on-chain differential), SwapBaseIn 9-account builder | `raydium-sdk-V2` @ `50aba7c` + live mainnet layout verification |
| `arb-kamino-klend` | 674 | Reserve decode, `available_liquidity`, flash-loan fee SF-parity math (A7 test), borrow/repay instructions, `raw_units_per_lamport` valuation | `Kamino-Finance/klend` @ `686913ee` |

## Layer 4 — Decision

| Crate | LOC | Responsibility |
|-------|-----|----------------|
| `arb-strategy` | 7,822 | `RouteGraph` + `bellman_best_cycle` (memoized V(m,a) exact-quote search, depth-boundary-aware candidate sets, budgets), cost model (`costs.rs`: PriceOracle, Token-2022 transfer-fee ceilings, double-entry zero-sum verification), risk gate (`risk.rs`), tx limits, BAMOS single-bin sizing, `MultiHopArbPlan::execution_shim` 2-hop projection |

## Layer 5 — Transaction & Execution

| Crate | LOC | Responsibility |
|-------|-----|----------------|
| `arb-tx` | 2,441 | Flash-loan arbitrage tx composition (borrow → swaps → repay), Transaction **V1** (SIMD-0385) sealing via `solana-message-4`/`solana-transaction-4`, base-fee math incl. secp256k1 precompile signers, `MIN_BUNDLE_TIP_LAMPORTS`, `jitodontfront` |
| `arb-executor` | 5,290 | Simulation-first executor: policy gating (Shadow vs live), `ComputeUnitLimitMode::Measured` two-pass CU, priority-fee estimation (`priority_fee.rs`), landing windows, Jito bundle submission path, store-to-view cycle |

## Layer 6 — Application

| Crate | LOC | Responsibility |
|-------|-----|----------------|
| `apps/bot` | 16,722 | `bot` binary: engine loop (`cycle.rs` incremental dirty-loop evaluation, batch hydration, optional-key tracking), WAL `SubmissionJournal` v4, `RealizedPnlLedger` v2, `transaction_reconciliation.rs` (lamport delta zero-sum incl. WSOL ATA rule), Telegram notifications, kill switch, `scan_multi` scanner (discovery → candidates → Bellman evaluation → reports), cu_probe / ws_probe / generate_loops bins |

## Dependency direction (enforced, no cycles)

```
arb-types → arb-errors → arb-math
     ↑            ↑
arb-config    protocol adapters (dlmm, damm-v2, raydium, kamino-klend)
     ↑            ↑
arb-provider  arb-protocol-interface
     ↑            ↑
arb-ingestion ┴ arb-state
                   ↑
              arb-strategy ── arb-tx
                   ↑             ↑
              arb-executor ──────┘
                   ↑
               apps/bot
```

## Ownership rules (from AGENTS.md, enforced in review)

1. Protocol crates never own HTTP/WS clients.
2. Each adapter owns only its protocol's decode/PDA/quote/instruction logic.
3. Quote engine never reimplements DEX math; optimizer never builds
   instructions; executor never calculates quotes.
4. Shared interface changes require an ADR (`docs/adr/0001–0004`).
