# Research index

Retrieved **2026-12-08**. Method and coverage limits are explicit. Nothing below is a claim that every Dysnix URL was read.

**Tags:** `Index`

Tag names are defined in [README.md](README.md). `Meteora` means a venue cross-reference only. Source IDs are [SOURCE_REGISTRY.md](SOURCE_REGISTRY.md). **Last updated** is the retrieval date of the note, not a git commit date. Every file in this folder was written or tagged on 2026-12-08. No original-brief filename is missing, so this index has no stubs.

## Document catalog

| Document | Tags | Sources | Last updated |
| --- | --- | --- | --- |
| [README.md](README.md) | `Index` | Folder overview; IDs in [SOURCE_REGISTRY.md](SOURCE_REGISTRY.md) | 2026-12-08 |
| [RESEARCH_INDEX.md](RESEARCH_INDEX.md) | `Index` | Session log below; S1–S4, S15, S16 | 2026-12-08 |
| [WEBSITE_INVENTORY.md](WEBSITE_INVENTORY.md) | `Index`, `RPC` | S1, S2, S3, S4 | 2026-12-08 |
| [SOURCE_REGISTRY.md](SOURCE_REGISTRY.md) | `Index` | S1–S29 | 2026-12-08 |
| [articles/](articles/) | Tags are on each file | S18–S29. Twelve per-article summaries. Earlier full reads (S5–S14) do not all have a file here yet | 2026-12-08 |
| [CHANGELOG.md](CHANGELOG.md) | `Index` | This tree | 2026-12-08 |
| [SOLANA_HFT_ARCHITECTURE.md](SOLANA_HFT_ARCHITECTURE.md) | `Solana HFT`, `Architecture`, `WebSocket`, `RPC` | S5, S17 | 2026-12-08 |
| [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md) | `Solana HFT`, `Architecture`, `Arbitrage`, `Jito`, `WebSocket`, `Tx Landing`, `Claims` | Synthesis of S5–S29 and S17. No new scrape | 2026-12-08 |
| [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md) | `Arbitrage`, `Solana HFT`, `Architecture`, `Meteora`, `Jito`, `Tx Landing` | Same synthesis, mapped to `Cargo.toml` members. DLMM math stays in the protocol KB | 2026-12-08 |
| [RECOMMENDATIONS_FOR_SOLANA_HFT.md](RECOMMENDATIONS_FOR_SOLANA_HFT.md) | `Solana HFT`, `WebSocket`, `Jito`, `Tx Landing`, `Yellowstone gRPC`, `ShredStream` | S5, S6, S7, S17, S18–S29 | 2026-12-08 |
| [SOLANA_ARBITRAGE.md](SOLANA_ARBITRAGE.md) | `Arbitrage`, `Solana HFT`, `Meteora`, `Jito`, `Tx Landing` | S7, S18, S22, S23, S26, S28 | 2026-12-08 |
| [SOLANA_MEV.md](SOLANA_MEV.md) | `MEV`, `Jito`, `Yellowstone gRPC`, `ShredStream`, `Tx Landing`, `Beam` | S6, S8 | 2026-12-08 |
| [JITO_AND_EXECUTION.md](JITO_AND_EXECUTION.md) | `Jito`, `Tx Landing`, `MEV`, `Beam` | S15, S5, S6 | 2026-12-08 |
| [TRANSACTION_LANDING.md](TRANSACTION_LANDING.md) | `Tx Landing`, `Jito`, `Solana HFT` | S15, S17, S5 | 2026-12-08 |
| [WEBSOCKET_AND_STREAMING.md](WEBSOCKET_AND_STREAMING.md) | `WebSocket`, `RPC`, `Solana HFT` | S17, S5, S26 | 2026-12-08 |
| [YELLOWSTONE_GRPC.md](YELLOWSTONE_GRPC.md) | `Yellowstone gRPC`, `RPC`, `WebSocket` | S5, S6, S11, S13 | 2026-12-08 |
| [SHREDS_AND_LOW_LATENCY.md](SHREDS_AND_LOW_LATENCY.md) | `ShredStream`, `Yellowstone gRPC`, `TxStream`, `RPC` | S5, S11, S12, S13 | 2026-12-08 |
| [RPC_INFRASTRUCTURE.md](RPC_INFRASTRUCTURE.md) | `RPC`, `WebSocket`, `Yellowstone gRPC` | S5, S11 | 2026-12-08 |
| [RPC_FAST_PRODUCT_ANALYSIS.md](RPC_FAST_PRODUCT_ANALYSIS.md) | `RPC`, `Pricing`, `Free tier`, `TxStream`, `Beam`, `WebSocket` | S10, S11, S12 | 2026-12-08 |
| [RPC_PROVIDER_COMPARISON.md](RPC_PROVIDER_COMPARISON.md) | `RPC`, `Pricing`, `Free tier`, `Yellowstone gRPC` | S9, S10, S16 | 2026-12-08 |
| [FREE_INFRASTRUCTURE_OPTIONS.md](FREE_INFRASTRUCTURE_OPTIONS.md) | `Free tier`, `Pricing`, `RPC`, `WebSocket` | S9, S10, S14, S16 | 2026-12-08 |
| [PERFORMANCE_BENCHMARKS.md](PERFORMANCE_BENCHMARKS.md) | `Benchmarks`, `RPC`, `ShredStream`, `TxStream` | S6, S11, S12 | 2026-12-08 |
| [HARDWARE_AND_DEPLOYMENT.md](HARDWARE_AND_DEPLOYMENT.md) | `Hardware`, `Solana HFT`, `RPC` | S5, S8 | 2026-12-08 |
| [OUTDATED_AND_UNVERIFIED_CLAIMS.md](OUTDATED_AND_UNVERIFIED_CLAIMS.md) | `Claims`, `Pricing`, `Benchmarks` | S6, S7, S9–S13, S18–S29 | 2026-12-08 |
| [OPEN_QUESTIONS.md](OPEN_QUESTIONS.md) | `Claims`, `Pricing`, `RPC`, `Jito` | S5, S6, S10, S14, S15 | 2026-12-08 |

## Methods that ran

| Method | Result |
| --- | --- |
| Context.dev `web-scrape` of `https://dysnix.com/robots.txt` and `https://rpcfast.com/robots.txt` | Succeeded (keyless, no `maxAgeMs`) |
| Context.dev `web-search` `site:dysnix.com` Solana queries | Succeeded when called with only `query`. `numResults` and `highlightsOptions` returned `KEYLESS_OPTION_REQUIRES_KEY` |
| Context.dev `web-map` | `Unauthorized` on basic and filtered calls. Sitemap inventory did not come from `web-map` |
| Context.dev `web-crawl` | `Unauthorized` |
| Context.dev `web-scrape` with `maxAgeMs`, `responseMode=full`, or `highlights` | Earlier in the day, refused or `fetch failed` on keyless options |
| Context.dev `web-scrape` `responseMode=full`, markdown only, `mainContentOnly=true`, no `maxAgeMs`, no highlights | Succeeded for the twelve URLs in [articles/](articles/) (S18–S29), 2026-12-08 continuation |
| Context.dev `mcp_auth` | Reported success, then map/crawl still unauthorized. Keyless scrape/search still worked |
| Cursor `WebFetch` of both `sitemap.xml` files and selected articles | Succeeded for the URLs listed in [WEBSITE_INVENTORY.md](WEBSITE_INVENTORY.md) |
| `user-solana-mcp` `Solana_Documentation_Search` | `fetch failed` twice. Official Solana docs were **not** loaded through MCP |
| Cursor `WebSearch` | Jito low-latency send docs and Helius pricing pages. A search for Solana’s public cluster “100 requests / 10 seconds” did **not** return that cluster page; it returned unrelated Solana Developer Platform rate limits |

Free Context.dev account (removes keyless limits, including map/crawl): https://www.context.dev/signup?utm_source=mcp&utm_medium=keyless

## Counts

| Metric | Value |
| --- | --- |
| Dysnix sitemap URLs (unique, parsed from `sitemap.xml`) | 282 |
| Dysnix sitemap URLs under `/blog/` | 118 |
| RPC Fast sitemap | Full XML retrieved. Solana-relevant URLs are listed in the inventory. Non-Solana chain marketing pages were inventoried from the sitemap and not scraped |
| Per-article summaries in `articles/` | 12 (S18–S29), written 2026-12-08 continuation. Full markdown was scraped. Bodies were not copied into the repo. The experience pass did not add article files |
| Experience write-up | [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md) and [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md), 2026-12-08, from notes already on disk |
| Articles read in full or near-full before that pass, still without their own `articles/` file | 9 (inventory “processed”: S5–S8, S13, and the duplicates/aliases noted there) |
| Articles fetched but only skimmed (headings / tables) | 2 (provider comparison S9; free-endpoint guide S14 after the comparison table) |
| In-flight digest scratch, not summarized by this pass | 8 files under `_sitemap_tmp/digests/`. Left for the other crawl so they are not scraped twice |
| Relevant URLs discovered and not body-scraped | Listed under inventory “discovered, not processed”, minus the twelve now in `articles/` |
| Inaccessible | `web-map` and `web-crawl` unauthorized. Blog category paths disallowed in `robots.txt` were not crawled. No login-gated dashboard, checkout, or docs host (`docs.rpcfast.com`) was opened |

## Topics covered in the written notes

File-level tags (Solana HFT, Arbitrage, MEV, Jito, RPC, Yellowstone gRPC, ShredStream, WebSocket, Tx Landing, Pricing, Free tier, Meteora-cross-ref, and the index/source/claim files) are in [README.md](README.md#topic-tags).

This retrieval wrote notes on the Solana HFT loop, two-pool arbitrage commentary, MEV pipeline, Jito bundles and tips, RPC and WebSocket, Yellowstone gRPC, shreds / ShredStream / TxStream, DoubleZero only as a discovered title, transaction landing, SWQoS, Beam, provider comparison, free tiers versus trials, benchmarks and their sample sizes, hardware and regions, and Kubernetes only as Dysnix’s general product line (not a Solana HFT requirement).

The continuation pass added twelve per-article files (S18–S29). New conflicts recorded there, and in the claims file: Jito stake 78% vs 95%+, Beam 50 ms vs the older 330 ms pair, TxStream plan name Velocity vs Stream, and a ShredStream “two minutes” claim beside millisecond races. The WebSocket guide (S26) still assigns a bounded `accountSubscribe` set to PubSub. That does not overturn the production WebSocket path.

Meteora appears only as a venue name in the arbitrage article (`Meteora-cross-ref`). Raydium, Orca, Phoenix, and PumpSwap are named the same way. No protocol math was copied.

## Official sources used this session

| Source | What it supported |
| --- | --- |
| https://docs.jito.wtf/lowlatencytxnsend/ (search snippet and saved page, 2026-12-08) | Bundles of up to 5 transactions, atomic and same-slot, minimum tip 1,000 lamports, `getTipAccounts`, default 1 request/second/IP/region, `bundleOnly=true` for single-tx revert protection. A received `bundle_id` is not inclusion |
| https://www.helius.dev/pricing.md and https://www.helius.dev/docs/billing/rate-limits (search snippets, 2026-12-08) | Helius Free: $0, 1M credits, 10 RPC rps, 1 `sendTransaction`/s, no mainnet gRPC, standard WebSocket, 5 WebSocket connections. Shreds listed at $1,000/month/IP and not on Free |

## Claims confirmed or rejected for this repo

Confirmed against Jito docs and this repo’s `MIN_BUNDLE_TIP_LAMPORTS = 1_000` and `MAX_JITO_BUNDLE_TXS = 5`: minimum tip and bundle size match.

Rejected as production policy here:

- “Do not use WebSocket as the primary feed.” This repo’s live account path is WebSocket. See `docs/03-live-data-and-websocket.md` and `apps/bot/src/yellowstone_grpc.rs`.
- “Run on `processed` commitment.” This repo uses `confirmed` because a multi-account atomic route must not quote reversible processed state.
- “Pack swaps with address lookup tables.” `arb-tx` seals Solana Transaction v1 and does not use ALTs.
- “Aperture / ShredStream / Yellowstone are required.” They are paid (or 1-hour trials) and are future-only.

Not confirmed: 99.8% TxStream win rate, Beam 330 ms vs 457 ms, 92% Jito stake, $720M MEV, 65,000 TPS, 80% SWQoS split, public RPC 100 requests/10s, sub-4 ms dedicated RPC, 99% landing. Details: [OUTDATED_AND_UNVERIFIED_CLAIMS.md](OUTDATED_AND_UNVERIFIED_CLAIMS.md).

## Pricing retrieval

All price figures below were read on **2026-12-08** from public HTML. They disagree across RPC Fast URLs. Do not pick one number as the live checkout price. Dashboard and invoice are the source of truth. See [RPC_FAST_PRODUCT_ANALYSIS.md](RPC_FAST_PRODUCT_ANALYSIS.md) and [FREE_INFRASTRUCTURE_OPTIONS.md](FREE_INFRASTRUCTURE_OPTIONS.md).

## Deferred — MVP complete

**Not required for the arb MVP.** Full sitemap crawl stopped **2026-12-08** on user request. Do not scrape these to “finish” the knowledge tree.

| Skipped | Reason |
| --- | --- |
| Remaining Dysnix / RPC Fast blog URLs (on the order of 50+, mostly the rest of ~118 Dysnix posts and non-Solana RPC Fast posts) | Marketing, DevOps, company news, or duplicate of a page already summarized |
| Eight `_sitemap_tmp/digests/` scratches (arb setup, HFT playbook, pool tracking, same-block, liquidation bot, trading-bot guide, AI-agent arb, RPC-for-arbitrage) | Substance already in [SOLANA_ARBITRAGE.md](SOLANA_ARBITRAGE.md), [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md), and [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md). Not promoted to `articles/` |
| Alpenglow, Firedancer, DoubleZero, Beam product posts, infrastructure-provider roundups | Titles only, or already contradicted in [OUTDATED_AND_UNVERIFIED_CLAIMS.md](OUTDATED_AND_UNVERIFIED_CLAIMS.md). Not inputs to the bot |
| `docs.rpcfast.com`, dashboards, checkout, terms, robots-disallowed category archives, GitHub clones of Yellowstone / Jito protos | Not opened. No keys, no live probes |

Article files kept: **12** (`articles/`, S18–S29). Topic notes cover arb, MEV, Jito, WebSocket vs gRPC vs shreds, RPC and free tier, landing, and SWQoS. Architecture source of truth: `docs/architecture/` (four files).
