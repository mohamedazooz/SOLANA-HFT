# Solana arbitrage notes (Dysnix)

**Tags:** `Arbitrage`, `Solana HFT`, `Meteora`, `Jito`, `Tx Landing`

Source: https://dysnix.com/blog/solana-arbitrage-bot-setup  
Published **2026-05-05**, updated **2026-09-15**. Author Maksym Bohdan. Summary only.

## What the article argues

Atomic arbitrage reverts the whole transaction if a leg fails, so inventory risk is smaller than on a non-atomic route. The article’s claim is that most bots still lose because the data feed and the submit path are late, not because the spread formula is wrong.

It splits the loop into five budgets: account stream `< 10 ms`, path search `< 20 ms`, assembly `< 10 ms`, bundle submit `< 30 ms`, inclusion in the next slot. Those numbers are **targets stated by the author**, not measurements from this repository. Class: **marketing** until someone publishes a method and a trace.

Venues named for mid-2026: Raydium CPMM and CLMM, Orca Whirlpools, Meteora DLMM, Phoenix, PumpSwap. Jupiter’s self-hosted aggregator is suggested as a quote sidecar. This repo already quotes Meteora DLMM, Raydium, and DAMM v2 locally. It does not depend on Jupiter. Adding Jupiter would be a new quote source and is **not** approved here. DLMM formulas stay in `docs/knowledge/protocols/meteora-dlmm/` and `docs/meteora/`.

## Feed and commitment

The article says RPC polling and WebSocket subscriptions are too slow, and that Yellowstone should be read at **`processed`**. It also says to filter specific pool accounts rather than whole programs, and to co-locate with the Geyser endpoint (cross-region **30–80 ms** is their figure, unverified).

This repository rejects `processed` as the quote commitment. `docs/03-live-data-and-websocket.md` uses **confirmed** because the strategy reads several accounts that must not be rolled back independently. A processed notification can move one pool and not the other. That is a correctness choice, not a latency oversight.

Server-side account filters are a real Yellowstone feature (see [YELLOWSTONE_GRPC.md](YELLOWSTONE_GRPC.md)). They are a **future option**. They are not a reason to remove WebSocket.

## Submit and tips

The article says 2024’s “Jito or nothing” path is incomplete, and names Astralane and QuickNode Lil-JIT as extra relays, plus multi-region fan-out (NY, Frankfurt, Tokyo). It says searchers often give **50–70%** of expected profit to the tip. That percentage is **unverified** (no dataset linked in the pages we read).

What matches this repo: simulate before sending a tipped transaction; do not hardcode tips; a failed bundle should not be treated as profit. What does not match: this repo does not fan out to Astralane or Lil-JIT. Those are third-party paid or partner routes. Future only.

## On-chain profit assertion

The article recommends an instruction that reverts if output is below a threshold. This repo simulates the sealed transaction and applies a risk gate off-chain. An on-chain assertion would be a program change, not an RPC change. It is not specified in the current adapters. Class: **future-only** design note, not an approved patch.

## Long-tail versus liquid SOL pairs

The article says two-leg arb on the deepest SOL pairs is saturated, and that thinner pools (launchpads, PumpSwap, Meteora DLMM) are less crowded and also smaller. That is a **strategy opinion**. This repo’s scope is an atomic two-pool route with a Kamino flash loan, not a launch sniper. Do not expand venue coverage from this article alone.

## Closing sales paragraph

Free Start plan, then Aperture (the article says **$499/mo** for full gRPC). That price does not match the pricing page fetched the same day (Aperture bundle printed as **$629/mo**). See [OUTDATED_AND_UNVERIFIED_CLAIMS.md](OUTDATED_AND_UNVERIFIED_CLAIMS.md). The free tier is real as a small RPC key; it is not a substitute for this bot’s WebSocket working set ([FREE_INFRASTRUCTURE_OPTIONS.md](FREE_INFRASTRUCTURE_OPTIONS.md)).

## Later articles (retrieved 2026-12-08)

Per-article notes live in [articles/](articles/). They do not replace the summary above. Points that change how this file should be read:

- RPC Fast’s [Solana MEV piece](articles/solana-mev.md) names Meteora next to Raydium, Orca, Phoenix, and Lifinity as an arbitrage venue. That is still a name, not a formula. DLMM math stays in `docs/knowledge/protocols/meteora-dlmm/`. Kamino is named there as a liquidation venue, which is a different product from this repo’s Kamino flash-loan adapter. MarginFi, Save, Lifinity, Phoenix, JIT liquidity, and launch sniping stay out of scope.
- The same page says a failed atomic arb loses only the fee. The [Jito explainer](articles/jito-explained-bundles-tips-mev-solana.md) also says a reverted bundle still pays the tip. Those sentences disagree. Until Jito’s send docs are re-read, keep the atomic reading: if the bundle fails as a bundle, the tip transfer fails with it. Do not add a tip that is paid on a reverting route because one paragraph said so.
- [Fees](articles/solana-transaction-fees-explained.md) and [dropped transactions](articles/why-do-solana-transactions-get-dropped.md) both say a priority fee cannot keep two arb legs together, and a Jito tip is the auction for that atomic case. That matches the current dispatcher. Their percentile bands (p50, p75, p90, “50–70% of profit”) are not a tip policy.
- [Landing-rate measurement](articles/solana-transaction-landing-rate.md) says to count at **confirmed**, in parallel, with at least 1,000 sends, and to keep failures in the denominator. That agrees with “a bundle id is not profit.” Their own Beam table on that page is n=20 and does not meet the rule they wrote. Do not import 50 ms vs 457 ms, or 100% success, as a result for this bot.
- [WebSocket subscriptions](articles/solana-websocket-subscriptions.md) still assigns a bounded `accountSubscribe` set to WebSocket, and only points at Yellowstone once the job is chain-wide or more than about 50 programs. This bot’s pool set is the first case. The other articles’ “WebSocket is obsolete” line is not the rule on that page.
- Stake share is 95%+ in the Jito explainer and 78% in the MEV piece. Neither number is a sizing input.
