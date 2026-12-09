# Solana MEV architecture (RPC Fast)

**Tags:** `MEV`, `Arbitrage`, `Jito`, `TxStream`, `Beam`, `Meteora`

**Source:** https://rpcfast.com/blog/solana-mev  
**Author:** Maksym Bogdan. **Published:** 2025-05-12. **Updated:** 2026-10-29. **Retrieved:** 2026-12-08.  
Summary only. This is the RPC Fast URL, not https://dysnix.com/blog/solana-mev-infrastructure (already used as S6).

## What the article argues

Solana MEV is framed as a latency race to the scheduled leader, not an Ethereum-style public-mempool gas auction. Sealevel parallelism is used to justify putting both arb legs in one transaction. Flash-loan shape listed: borrow, swap, reverse swap, repay, all atomic, with only the fee lost if a leg fails. That “only the fee” sentence conflicts with the Jito explainer’s “the tip is still paid on revert.” Both are vendor sentences. Prefer the atomic-bundle reading until Jito docs are re-read. See [jito-explained-bundles-tips-mev-solana.md](jito-explained-bundles-tips-mev-solana.md).

Strategy categories named: DEX arbitrage (Raydium, Orca, Meteora, Phoenix, Lifinity), lending liquidations (Kamino, MarginFi, Save), backruns, JIT liquidity, and launchpad sniping. Meteora is a venue name. Pool math stays in `docs/knowledge/protocols/meteora-dlmm/`.

Failure rate “more than 55%” of public MEV transactions is **unverified**. Infrastructure list: gRPC instead of WebSocket polling, multi-region Jito, live tip calibration, pre-flight simulation, fast retry. Aperture TxStream “~95% predicted execution, +791 µs” is the same unverified product claim as on the landing playbook.

Alpenglow is written as if 150 ms finality is already the slot model (“strategies that worked at 400 ms slots no longer work the same way”). This repo’s docs still use a ~400 ms slot heartbeat. Do not change that from this page. The Alpenglow explainer URL is still unread.

## Numbers that disagree with sibling pages

| Claim on this page | Conflict |
| --- | --- |
| More than 78% of stake on Jito-Solana | 95%+ on the Jito explainer (updated 2026-09-07). 92–93% already in the claims file. Three vendor figures, none checked against a stake dashboard |
| Jito-routed bundles are 24%+ of validator non-base-fee revenue; $480M+ cumulative searcher profit through Q2 2026; $30–50M monthly | Not the same series as the $720M Helius H1 2025 figure. All unverified |
| Public mainnet-beta median slot lag 3–4 slots (table text also says 3.4) and 20 ms p99 read as the competitive bar | Unverified |
| TxStream first in 77.6% of races vs ShredStream (231 µs median lead) and 99.97% vs Yellowstone (7.77 ms median lead) | Not the same experiment as the 5.02 ms / 99.8% three-minute race already logged |
| Beam 50 ms vs 457 ms | Repeated. See [solana-transaction-landing-rate.md](solana-transaction-landing-rate.md) |
| Landing ~71% public, ~88% generic provider | No sample size on this page |
| Magneta Labs: landing 84% → 96.1%, submit p99 95 ms → 22 ms, backrun capture “roughly doubled,” failed txs −71% | Unverified case study. A separate Magneta URL exists and was not scraped in this pass |
| Sustained 3,000–5,000 TPS excluding votes; failed tx ~5,000 lamports | The TPS band is already classed as marketing. 5,000 lamports is the base signature fee, not a full cost once a tip is attached |
| Frankfurt SaaS at Equinix FR13; dedicated from $2,200/mo; gRPC stream caps Stream 10 / Aperture 25 | Region matches other RPC Fast pages. Caps conflict with older stream-count rows in the claims file. Price not re-checked at checkout |

## Mapping onto SOLANA-HFT

Atomic two-pool arb with a flash loan is the shape this repo already builds, with **Kamino** as the loan adapter, not an unnamed “flash loan provider,” and not a three-hop route. MarginFi, Save, Lifinity, Phoenix, and JIT liquidity are out of scope.

Replacing WebSocket with gRPC is **rejected** for production. Simulation before submit is **approved**. Nothing on this page authorizes a new venue or a live-submit flag.

No code blocks were in the scraped body.
