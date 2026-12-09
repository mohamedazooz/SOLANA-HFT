# Source registry

**Tags:** `Index`

Date of this registry: **2026-12-08**.

| ID | Source | Kind | Used for | Independence |
| --- | --- | --- | --- | --- |
| S1 | https://dysnix.com/sitemap.xml | Vendor URL list | Inventory count 282 | Primary for Dysnix URL discovery |
| S2 | https://dysnix.com/robots.txt | Vendor crawl rules | Disallowed paths | Primary |
| S3 | https://rpcfast.com/sitemap.xml | Vendor URL list | Solana URL slice | Primary |
| S4 | https://rpcfast.com/robots.txt | Vendor crawl rules | Disallowed paths | Primary |
| S5 | https://dysnix.com/blog/solana-rpc-strategy-and-infrastructure-for-hft-bots | Vendor article, 2026-10-28 / updated 2026-10-29 | HFT loop, feeds, fees, SWQoS, bundles | Author is Dysnix; RPC Fast is their product. Benchmarks are self-reported |
| S6 | https://dysnix.com/blog/solana-mev-infrastructure | Vendor article, 2026-11-05 | MEV pipeline, private mempool explanation, Beam vs Helius vs Jito table | Same. Article states Beam figures are their own 20-run test |
| S7 | https://dysnix.com/blog/solana-arbitrage-bot-setup | Vendor article, 2026-05-05 / updated 2026-09-15 | Arb latency budgets, venues, commitment advice | Marketing close sells Aperture. Technical middle is still vendor |
| S8 | https://dysnix.com/blog/mizar-dysnix-solana-nodes-case-study | Vendor case study, 2025-06-23 / updated 2026-09-16 | What one customer said they run | Customer quotes are not measurements we reproduced |
| S9 | https://dysnix.com/blog/helius-vs-quicknode-vs-alchemy-vs-chainstack-vs-rpcfast | Vendor comparison, prices “checked” 2026-10-27, page updated 2026-11-10 | Older price snapshot | Stale relative to the 2026-12-04 pricing page. Disclaimer says performance is attributed to publishers |
| S10 | https://rpcfast.com/pricing | Vendor pricing, sitemap lastmod 2026-12-04, fetched 2026-12-08 | Free tier and bundle numbers **as printed that day** | Conflicts with S11, S12, S13 |
| S11 | https://rpcfast.com/solana-data-streaming | Product page, lastmod 2026-12-04 | Feed semantics and a second price list | Conflicts with S10 |
| S12 | https://rpcfast.com/aperture-grpc | Product page, lastmod 2026-12-04 | TxStream behavior and a third price list | Conflicts with S10 and S6 ($499 Aperture in the MEV article) |
| S13 | https://rpcfast.com/blog/shredstream-vs-geyser-vs-standard-rpc | Article updated 2026-10-29 | Feed comparison; prices $49/$299/$399/$549 and dedicated from $2,200 | Price list does not match S10 |
| S14 | https://rpcfast.com/blog/free-solana-rpc-endpoints | Article updated 2026-12-01; author scan date 2026-11-30 | Competitor free-tier table | Secondary. Competitor cells were not all re-opened. Helius row was partly checked against S16 |
| S15 | https://docs.jito.wtf/lowlatencytxnsend/ | Protocol vendor docs, fetched 2026-12-08 | Bundle rules and default rate limit | Best source this session for Jito send behavior. Not a landing-rate study |
| S16 | https://www.helius.dev/pricing.md and https://www.helius.dev/docs/billing/rate-limits | Competitor docs, search snippets 2026-12-08 | Helius Free limits | Independent of Dysnix. Snippets, not a full pricing-page scrape |
| S17 | This repository: `docs/03-live-data-and-websocket.md`, `docs/JITO_EXECUTION.md`, `docs/WEBSOCKET_SNAPSHOT_ARCHITECTURE.md`, `apps/bot/src/yellowstone_grpc.rs`, `Cargo.toml` members | Local implementation | Mapping | Primary for “what this repo does” |
| S18 | https://rpcfast.com/blog/jito-explained-bundles-tips-mev-solana | Vendor article, 2026-05-21 / updated 2026-09-07 | Bundle rules, tip vs fee, BAM, ShredStream | Same author as S7. Not independent of S19 |
| S19 | https://rpcfast.com/blog/how-to-improve-your-jito-bundle-landing-rate-on-solana | Vendor article, 2026-07-13 / updated 2026-09-07 | Landing-rate failure buckets | Repeats S18’s percentages |
| S20 | https://rpcfast.com/blog/how-to-land-transactions-solana | Vendor article, 2026-03-15 / updated 2026-11-06 | Drop surfaces, SWQoS, Beam caps | Cites SIMD-286 with a CPI-nesting GitHub path. Citation does not support the 100M CU claim |
| S21 | https://rpcfast.com/blog/solana-transaction-landing-rate | Vendor article, 2026-09-30 | How to measure landing rate | Method is useful. The printed Beam table is n=20 and misses the method’s own n≥1,000 rule |
| S22 | https://rpcfast.com/blog/solana-mev | Vendor article, 2025-05-12 / updated 2026-10-29 | MEV categories, venue names | Not S6. Stake figure (78%) conflicts with S18 (95%+) |
| S23 | https://rpcfast.com/blog/why-do-solana-transactions-get-dropped | Vendor article, 2026-06-03 / updated 2026-10-29 | Four drop causes, local fees | Fee band is a slogan |
| S24 | https://dysnix.com/blog/solana-node-providers | Vendor comparison, 2026-01-25 / updated 2026-09-16 | Provider list, another $499 Aperture price | Latency table has no method |
| S25 | https://dysnix.com/blog/dysnix-roadmap-mev-projects | Vendor services piece, 2023-07-10 / updated 2026-09-15 | Kubernetes roadmap, EVM simulator | Body still describes an Ethereum-style mempool. Not a Solana design |
| S26 | https://rpcfast.com/blog/solana-websocket-subscriptions | Vendor article, 2026-06-24 / updated 2026-11-06 | Which PubSub method fits which job | The page that still assigns a bounded account set to WebSocket |
| S27 | https://rpcfast.com/blog/solana-swqos-staked-connections | Vendor article, 2026-07-07 / updated 2026-09-07 | SWQoS vs fees vs bundles, Beam routes | 80% TPU figure is cited to Solana docs that were not re-opened |
| S28 | https://rpcfast.com/blog/solana-transaction-fees-explained | Vendor article, 2026-06-05 / updated 2026-09-07 | Base fee, priority-fee formula, local markets | Formula matches the design already in this repo. Percentiles are not |
| S29 | https://rpcfast.com/blog/integration-guide-jito-shreadstream-rust-typescript-go | Vendor guide, 2025-12-18 / updated 2026-07-16 | Client library names for ShredStream | Code was not copied. “~2 minutes earlier” conflicts with millisecond claims on S18–S22 |

## Claim classes used in the other files

- **Verified:** matches S15 or S17 (or both) on a specific rule.
- **Partially verified:** the mechanism is real in public docs or in this repo, but the vendor’s number, date, or percentage was not reproduced.
- **Outdated:** a newer page from the same vendor contradicts it, or it fights a decision already recorded in this repo.
- **Marketing:** a superlative or a recommendation to buy, without a method we can rerun.
- **Unverified:** cited to a third party or to an unfetched benchmarks page, and not checked here.

## GitHub

No Dysnix or Jito repository was cloned. The Aperture page names `dysnix/aperture-grpc-client` and `txstream.proto`. The HFT article names Jito `mev-protos` for shred decoding. Those are references, not vendored code.
