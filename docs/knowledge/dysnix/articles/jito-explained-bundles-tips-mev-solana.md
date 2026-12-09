# Jito explained: bundles, tips, and MEV (RPC Fast)

**Tags:** `Jito`, `MEV`, `ShredStream`, `Tx Landing`, `Arbitrage`

**Source:** https://rpcfast.com/blog/jito-explained-bundles-tips-mev-solana  
**Author:** Maksym Bogdan. **Published:** 2026-05-21. **Updated:** 2026-09-07. **Retrieved:** 2026-12-08.  
Summary only. Vendor article. RPC Fast is the author’s product. Benchmarks are self-reported.

## What the article argues

Jito is described as the default path for time-sensitive Solana inclusion: a Block Engine simulates and ranks bundles, a Jito-Solana leader includes winners, and tips settle through tip-payment and tip-distribution programs. A relayer delay is described as the window that lets searchers back-run or compete. The article treats submission as multi-relay routing (Jito Block Engine, Astralane, QuickNode Lil-JIT, raw RPC fallback) across NY, Frankfurt, Tokyo, and Amsterdam.

A bundle is up to five transactions, sequential and atomic in one slot. The article says a tip transfer to one of eight tip accounts is required, minimum 1,000 lamports, and that the tip should sit in the last transaction. It separates tips (Block Engine auction) from priority fees (leader fee market). Auction ranking is described as tip per compute unit, with non-conflicting bundles packable together.

ShredStream is described as a direct shred feed that skips Turbine fan-out. BAM (Block Assembly Marketplace) is described as TEE builders, proposer-builder separation, and application-controlled execution, rolled out on mainnet on 2025-09-25, with fees directed to the Jito DAO under JIP-24. The article says BAM does not replace ordinary bundles.

The searcher loop it sketches: detect, search, build (it recommends address lookup tables), `simulateBundle`, then multi-region submit. It also names `jitodontfront` as an account prefix that stops the engine accepting a bundle that front-runs yours. That is a protection name only. This note does not reproduce an instruction layout.

## Numbers (all unverified here)

| Claim | Class |
| --- | --- |
| 95%+ of active stake on Jito-Solana by mid-2026 | Unverified. Conflicts with 78% on [solana-mev.md](solana-mev.md) and with 92–93% already logged in [OUTDATED_AND_UNVERIFIED_CLAIMS.md](../OUTDATED_AND_UNVERIFIED_CLAIMS.md) |
| Tips are 60%+ of priority-fee volume | Unverified |
| Competitive tip is 50–70% of expected profit | Unverified. Same slogan as the Dysnix arbitrage article |
| ShredStream is 50–200 ms earlier than Turbine | Unverified |
| Internal Q1 2026 paired bundles (~50,000): public landing &lt;30%, shared 70–75%, dedicated 94%; p99 submit 45 ms and time-to-leader &lt;30 ms on dedicated | Unverified. Author says the table is an illustrative aggregate |
| JitoSOL ~$2.92B TVL, Q3 2025 protocol fees ~$4.7M, BAM ~$15M projected, 3B+ bundles, 3.75M+ SOL tips | Unverified |
| Detect &lt;50 ms, search &lt;20 ms, build &lt;10 ms, simulate &lt;20 ms, submit &lt;30 ms, pipeline &lt;50 ms | Author targets, not measurements of this repo |

Minimum tip 1,000 lamports and a five-transaction cap match Jito’s low-latency send docs already recorded as S15. “Tip must be the last transaction” was **not** re-checked against those docs in this pass. Treat it as a vendor constraint until S15 is re-read.

The same article says a reverted bundle still pays the tip, and also says atomic failure drops the whole bundle. Those two sentences do not agree. The atomic reading matches “all succeed or none do.” The “tip still paid” sentence is the one to distrust unless a Jito doc says otherwise. See the same split in [solana-mev.md](solana-mev.md).

## Mapping onto SOLANA-HFT

| Article | This repo |
| --- | --- |
| Bundle size 5, minimum tip 1,000 lamports | Already the dispatcher rule. **Approved** to keep |
| Simulate before submit | Already required. **Approved** |
| Do not hardcode tips | **Approved**. Do not adopt 50–70% of profit as a formula |
| `processed` Geyser plus ShredStream as the primary feed | **Rejected** for production. Live accounts stay WebSocket at confirmed |
| Address lookup tables | **Rejected** on Transaction v1 |
| Astralane, Lil-JIT, multi-region fan-out, BAM, `jitodontfront` | **Future-only**. No new dependency from this page |
| On-chain profit assertion | **Future-only**. Needs a program change and an ADR |
| Meteora named beside Raydium, Jupiter, Pump.fun, Photon | Venue name only. No DLMM math on this page |

No code blocks were in the scraped body.
