# Solana transaction landing rate: measurement (RPC Fast)

**Tags:** `Tx Landing`, `Benchmarks`, `Claims`, `Beam`

**Source:** https://rpcfast.com/blog/solana-transaction-landing-rate  
**Author:** Maksym Bogdan. **Published:** 2026-09-30. **Updated:** 2026-09-30. **Retrieved:** 2026-12-08.  
Summary only. This page is the most useful of the landing set because it argues against headline percentages.

## What the article argues

A landing rate without commitment, fee, window, and sample is not comparable. Three finish lines: processed/accepted (~0.4 s, may be on a fork), confirmed (~1–2 s, supermajority vote), finalized (~13 s). It says about 5% of blocks never finalize, so an accepted rate can sit about five points above a finalized rate for the same sends. It says no confirmed block has ever been rolled back. That last sentence is the article’s reading of Solana’s confirmation guide. It was **not** re-opened in Solana docs this pass (Solana MCP failed earlier in this research tree).

Five distorting variables: priority fee, time of day, observation window, dropping failed attempts from the denominator, and commitment. It cites an arXiv HTML page (`2504.18055`) for a 58.43% bot-transaction failure rate. That paper was **not** opened here.

Protocol it recommends:

1. One transaction shape, one compute limit, one priority fee.
2. Headline counted at **confirmed**.
3. Send every path in parallel in the same slot window.
4. At least 1,000 sends per path.
5. Log signature, submit time, path, fee, submit slot, confirm slot, and failures.
6. Rate = confirmed / all attempts, including timeouts.

Paths named for a fair test: Jito `sendBundle`, Temporal Nozomi (page says their docs want at least 0.001 SOL tip and CU price at least 1,000,000), NextBlock, QuickNode Lil-JIT (minimum tip 1,000 lamports). It says Nozomi discounts priority from the last 30 minutes of your own landing rate, so a cold path measures the penalty.

Beam is described as a router over Nozomi, Astralane, bloXroute, and Falcon, not as a rival of those networks. It repeats average delivery ~50 ms versus ~457 ms standard RPC.

## Their own table versus their own protocol

Figures attributed to the Beam/Aperture benchmark post and the May 2026 update, “measured at confirmed”:

| Metric | Beam | Baseline |
| --- | --- | --- |
| Average submit-to-landed | 50 ms | 457 ms |
| P90 | 589 ms | 1,066 ms |
| Average slot delay | 0.40 | 0.65 |
| Worst slot delay | 1 | 4 |
| Same-slot inclusion | 12 of 20 | 12 of 20 |
| Success ratio | 100% | 100% |

Same-slot inclusion is **n = 20**. The article’s own rule is n ≥ 1,000. The 100% success line on that sample does not meet the protocol this page just defined. The 50 ms versus 457 ms pair also disagrees with the earlier “Beam 330 ms vs 457 ms, n=20” line in [OUTDATED_AND_UNVERIFIED_CLAIMS.md](../OUTDATED_AND_UNVERIFIED_CLAIMS.md). Class: **unverified**, and internally inconsistent across RPC Fast URLs. The article itself says some published figures do not yet meet this bar.

## Mapping onto SOLANA-HFT

Counting inclusion at confirmed, and refusing to drop failed sends from the denominator, matches how this repo treats landing: a bundle id is not profit, and finalized economic deltas are the result. Building this harness was **not** part of this pass. Do not encode 99% or 100% as an SLO.

Nozomi’s 0.001 SOL minimum is a third-party product rule. It is not a reason to raise this repo’s Jito minimum above 1,000 lamports.
