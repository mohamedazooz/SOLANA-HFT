# Outdated and unverified claims

**Tags:** `Claims`, `Pricing`, `Benchmarks`

Retrieval **2026-12-08**. “Rejected” means “do not use this claim to change the repo.” It does not mean the vendor was lying. It means we did not confirm it, or a newer page contradicts it.

## Price contradictions (same vendor, same week)

These are **outdated** as soon as they are quoted without the URL and the day.

| Claim | Page | Conflicts with |
| --- | --- | --- |
| Aperture $499/mo | Arbitrage article (updated 2026-09-15), MEV article (2026-11-05), and node-provider article (updated 2026-09-16, S24) | Pricing page $629/mo; Aperture product page bundle $699 |
| TxStream “without simulation” on Velocity vs on Stream | WebSocket article S26 says Velocity. SWQoS article S27 and the fees article S28 say Stream. The MEV article S22 says Velocity | Same-day pages, different plan names. Dashboard is the source of truth |
| Start plan WebSocket “1 concurrent connection” | S26 | Older free-tier note in this tree says 3 subscriptions. Connections and subscriptions were not shown to be the same counter |
| Stream / Focus $249 and $45 | Comparison article, prices checked 2026-10-27 | Pricing page Focus $44, Stream $314 |
| Paid ladder $49 / $299 / $399 / $549 | Shreds article, updated 2026-10-29 | December bundle names and dollars |
| Yellowstone $269 vs $299 for 5 streams | Pricing page vs streaming page, both lastmod 2026-12-04 | Each other |
| Simulation add-on $179 vs $199 | Pricing page vs Aperture page | Each other |
| Beam step $45 vs $50 | Pricing page vs streaming page | Each other |
| Velocity “$1,482 billed every 3 months” vs Velocity bundle $549 | Pricing page vs Aperture page | Each other. The pricing HTML did not clearly separate “per month” from “per quarter” on that line |
| Yellowstone stream counts 5 vs 10 on Stream, 15 vs 25 on Aperture | Pricing page vs shreds article | Each other |
| Dedicated from $2,200/mo | Several articles | Dedicated page not opened on 2026-12-08 |

Free-tier shape (1.5M CU, 15 rps, no mainnet gRPC) is the stable part. Paid numbers are not.

## Latency numbers that must not be merged

| Claim | Class | Note |
| --- | --- | --- |
| WebSocket 150–300 ms behind | Unverified | No capture |
| Yellowstone 50–100 ms faster than WebSocket | Unverified | Different baseline from the next row |
| TxStream 5.02 ms median ahead of Yellowstone, 99.8% of one 3-minute run | Unverified vendor benchmark | Method is described. Not reproduced. Easy to oversell as “a slot faster” |
| ShredStream saves hundreds of ms, or 120 ms / 270 ms p99 | Unverified | Not the same experiment as the 5 ms race |
| Beam 330 ms vs 457 ms, n=20, 100% landed | Unverified | Delay only. Author calls n small |
| Beam 50 ms average vs 457 ms, P90 589 vs 1,066, same-slot 12 of 20 | Unverified | S21. Different millisecond pair from the row above. Sample is 20, while the same page requires 1,000 |
| Bundle landing &lt;30% / 70–75% / 94% by tier, ~50,000 paired submits, Q1 2026 | Unverified | S18. Author calls the table illustrative |
| TxStream first in 77.6% of races vs ShredStream (231 µs) and 99.97% vs Yellowstone (7.77 ms) | Unverified | S22. Not the 5.02 ms / 99.8% race |
| ShredStream “~2 minutes” ahead of Yellowstone | Unverified | S29, cited to docs.rpcfast.com, which was not opened. Conflicts with every millisecond claim above |
| Magneta Labs landing 84% → 96.1%, p99 95 ms → 22 ms | Unverified | S22 case study. Separate Magneta URL not scraped |
| Sub-4 ms RPC and 99% landing | Marketing | No method |
| 0.1 ms inside Equinix FR13 | Unverified | Possible for same-site RTT, not measured here |
| Colocation 5–10× | Unverified | “Internal” |
| Simulation under 1 ms (Kolibrio nav) | Unverified | Page not read |

## Market statistics

| Claim | Class |
| --- | --- |
| $720M Solana MEV, Helius H1 2025 report | Unverified. Report not opened |
| Jito fees $4.7M in Q3 2025 | Unverified |
| 92–93% of stake on Jito-Solana | Unverified this session |
| 95%+ stake (S18) and 78% stake (S22) | Unverified. Three vendor figures. Do not pick one |
| Jito tip still paid when the bundle reverts (S18) vs only the fee is lost (S22) | The two sentences conflict. Atomic failure is the reading used in the arb note until Jito docs are re-read |
| 65,000 TPS theoretical, 4,000–6,000 “real” | Marketing. Not used for sizing |
| Over 70% of sniper bots chase sub-50 ms RPC and only 10% profit | Marketing. No study linked in the fetched text |
| Searchers pay 50–70% of profit as tips | Unverified |
| Public RPC 100 requests / 10 seconds | Unverified **this session**. Author of the free-endpoint article says they checked Solana docs on 2026-11-30. Our search did not return that cluster page |
| SWQoS reserves 80% of leader TPU | Mechanism is the public SWQoS design. The 80% figure was not re-read from Solana docs (MCP failed) |
| Alpenglow has rolled out; 150 ms finality | S22 writes 150 ms finality as already in force. The explainer URL is still unread. Do not change this repo’s ~400 ms slot heartbeat |
| Firedancer on mainnet | Snippet only. Not reviewed |

## Technical advice rejected for this codebase

| Advice | Why |
| --- | --- |
| Primary feed must be gRPC or shreds | Production ingestion is WebSocket. The gRPC worker does not connect |
| Quote at `processed` | Multi-account arb uses confirmed and fails closed on gaps |
| Build with address lookup tables | Transaction v1 path does not use ALTs |
| Jupiter sidecar as the quote engine | Breaks adapter ownership and integer quote control |
| Hardcoded tips of 0.001–0.1 SOL | Jito’s published minimum is 1,000 lamports. This repo rejects non-zero tips below that and does not hardcode a market tip |
| “You are late if you use WebSocket” as a defect | Best-effort PubSub is a known limit, already handled with snapshots |

## Marketing that is labeled as such in the source

The MEV article says RPC Fast is their product and the Beam test is theirs. The comparison article says it is not an independent five-way benchmark. Prefer those sentences over the headlines.

## Case-study claims

Mizar quotes, 80 TB/month, 30-minute Agave upgrades, and “fastest gRPC” are **unverified** customer or vendor statements. They illustrate a dedicated-node indexer. They are not measurements of this bot.
