# Meteora DLMM knowledge base

> **Location:** [`docs/knowledge/protocols/meteora-dlmm/`](.)
> — protocol math and SDK evidence, separate from infrastructure research in
> [`docs/knowledge/dysnix/`](../../dysnix/README.md).

Canonical notes for `lb_clmm` (classic Meteora DLMM) as used by SOLANA-HFT.

This directory is the protocol reference. It does not replace the pinned
`commons` crate, and it does not describe DLMM Pro or DAMM v2.

**Pinned SDK:** `commons` from `https://github.com/MeteoraAg/dlmm-sdk` at
`1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1` (workspace `Cargo.toml` and
`crates/arb-meteora-dlmm/Cargo.toml`).

**Program id (SDK constant, mainnet and devnet):**
`LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo`.

**Retrieval date for external pages:** 2026-12-08. See
[`SOURCE_REGISTRY.md`](SOURCE_REGISTRY.md).

## Evidence classes

| Class | Meaning |
| --- | --- |
| `VERIFIED_ON_CHAIN` | Observed from a deployed account, transaction, or program binary in this research pass. |
| `VERIFIED_IN_OFFICIAL_SOURCE` | Read from a public program repository that is the implementation. |
| `VERIFIED_IN_OFFICIAL_SDK` | Read from the pinned `dlmm-sdk` `commons` or IDL at `1532e54`. |
| `VERIFIED_IN_DOCUMENTATION` | Read from `docs.meteora.ag` (or Solana official docs) on the retrieval date. |
| `INDEPENDENTLY_REPRODUCED` | Recomputed in integer arithmetic from the SDK formula, without a live pool. |
| `THIRD_PARTY_REFERENCE` | Vendor blog, comparison page, or other non-protocol source. |
| `UNVERIFIED` | Not checked against the cited artifact in this pass. |
| `HYPOTHESIS` | Inference that still needs a source. |

The on-chain `lb_clmm` program **source** is not in the pinned SDK tree. The
pinned tree does ship the BPF artifact `artifacts/lb_clmm.so` (SHA-256
`2BBC929A4D7FBE8E8266BAE88CD9F4D5DA6DB42719326C2E24A58244C6A6D77B`), and
`crates/arb-meteora-dlmm/tests/fixtures/artifacts/` holds a byte-identical copy.
Program-binary parity has **not** been executed yet, so nothing in this
knowledge base is `VERIFIED_ON_CHAIN` until
[`ON_CHAIN_VALIDATION.md`](ON_CHAIN_VALIDATION.md) runs green.

## Do not mix products

| Product | Program shape | Math |
| --- | --- | --- |
| DLMM (`lb_clmm`) | Bin ladder, bin step in bps | This directory |
| DLMM Pro | Tick-based concentrated liquidity | `docs.meteora.ag/core-products/dlmm-pro/` |
| DAMM v2 (`cp-amm`) | Constant product or one sqrt-price range | Separate adapter and docs |

DLMM Pro dynamic-fee examples (sqrt-price ticks, `getDynamicFeeParams`) are a
different program. Do not copy them into `lb_clmm` quotes.

## Code and site maps (read before editing)

1. [`SDK_SOURCE_INDEX.md`](SDK_SOURCE_INDEX.md) — pinned `commons` files and symbols
2. [`REPO_CODE_INDEX.md`](REPO_CODE_INDEX.md) — every DLMM-related path in this repo
3. [`OFFICIAL_DOCS_PAGES.md`](OFFICIAL_DOCS_PAGES.md) — `docs.meteora.ag` lb_clmm pages and SDK tree
4. [`archives/`](archives/README.md) — offline code blocks and page snapshots from the official site

## Read order

1. [`SOURCE_REGISTRY.md`](SOURCE_REGISTRY.md) and [`RESEARCH_INVENTORY.md`](RESEARCH_INVENTORY.md)
2. [`01-accounts-and-pdas.md`](01-accounts-and-pdas.md)
3. [`02-bin-price-and-liquidity.md`](02-bin-price-and-liquidity.md)
4. [`03-swap-algorithm.md`](03-swap-algorithm.md)
5. [`04-dynamic-fees.md`](04-dynamic-fees.md)
6. [`05-token-2022.md`](05-token-2022.md)
7. [`06-numerical-validation.md`](06-numerical-validation.md)
8. [`07-arbitrage-mathematics.md`](07-arbitrage-mathematics.md)
9. [`08-ingestion-and-performance.md`](08-ingestion-and-performance.md)
10. [`IMPLEMENTATION_GAP_ANALYSIS.md`](IMPLEMENTATION_GAP_ANALYSIS.md)
11. [`CALCULATION_METHOD_AUDIT.md`](CALCULATION_METHOD_AUDIT.md) — **commons vs adapter**, fee modes, depth hints, test evidence
12. [`VALIDATION_TEST_VECTORS.md`](VALIDATION_TEST_VECTORS.md)
13. [`ON_CHAIN_VALIDATION.md`](ON_CHAIN_VALIDATION.md)
14. [`OPEN_QUESTIONS.md`](OPEN_QUESTIONS.md)

Older notes under `docs/meteora/` and `docs/DYNAMIC_FEES.md` remain. Where they
disagree with the pinned SDK, the SDK wins and the conflict is recorded in
the gap analysis.

RPC, WebSocket quotas, Jito landing, and vendor streaming products are in
[`../../dysnix/README.md`](../../dysnix/README.md). Those notes do not change DLMM
math. Production account ingestion stays WebSocket.

## Exact-in execution admission

A DLMM exact-in quote is executable only when the pinned `commons::quote_exact_in`
result has `amount_left == 0`. A successful Rust `Result` is not itself enough:
commons can represent a partial fill when supplied bin arrays run out, while
the on-chain swap rejects `NotConsumingFullAmountIn`. Keep this gate in the
adapter and in any future quote worker or sizing wrapper.
