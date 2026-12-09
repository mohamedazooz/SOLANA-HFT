# Website inventory

**Tags:** `Index`, `RPC`

Retrieved **2026-12-08**. Classification is by topic, not by vendor ranking.

## robots.txt

Dysnix (`https://dysnix.com/robots.txt`): `User-agent: *` disallows `/post-categories/devops-opinion`, `/post-categories/kubernetes`, `/post-categories/blockchain`, `/post-categories/devsecops`, selected case URLs, `/blog/blockchain-cost-reduction-cases-by-dysnix`, and a few form/copy pages. Sitemap: `https://dysnix.com/sitemap.xml`.

RPC Fast (`https://rpcfast.com/robots.txt`): disallows `/terms`, `/privacy`, `/404`, `/b2b-transaction-simulator`, `/mempool-stream-for-enterprise`, `/all-in-solution-form`, `/node-guide`, `/solana-black-friday`. Sitemap: `https://rpcfast.com/sitemap.xml`. Those disallowed URLs were not fetched.

## Dysnix sitemap

282 unique URLs. 118 are `/blog/…`. The rest are service pages (DevOps, Kubernetes, cloud, MLOps, validators, dedicated nodes) and case studies. Lastmod values in the sitemap cluster on **2026-09-15** for many URLs, which is older than several article “updated” dates. The sitemap is a URL list, not proof a page is current.

### Solana-relevant Dysnix URLs

| URL | Topic | Status |
| --- | --- | --- |
| https://dysnix.com/blog/solana-rpc-strategy-and-infrastructure-for-hft-bots | HFT, RPC, shreds, SWQoS, Jito, landing. Published 2026-10-28, updated 2026-10-29. Author Maksym Bohdan | Processed (full fetch) |
| https://dysnix.com/blog/solana-hft-execution-guide | Search hit. WebFetch returned the HFT article above; Context compact scrape canonicalized to the same strategy URL | Same document, not a second article |
| https://dysnix.com/blog/solana-mev-infrastructure | MEV, feeds, bundles, Beam. 2026-11-05 | Processed |
| https://dysnix.com/blog/solana-rpc-for-mev | WebFetch body is the same MEV article (same title, date, image) | Duplicate of the MEV URL for content purposes |
| https://dysnix.com/blog/solana-arbitrage-bot-setup | Arbitrage pipeline. 2026-05-05, updated 2026-09-15 | Processed |
| https://dysnix.com/blog/mizar-dysnix-solana-nodes-case-study | Case study. 2025-06-23, updated 2026-09-16 | Processed |
| https://dysnix.com/blog/helius-vs-quicknode-vs-alchemy-vs-chainstack-vs-rpcfast | Provider comparison. 2026-11-09, updated 2026-11-10. Prices checked by the author on 2026-10-27 | Skimmed (opening, table, disclaimer) |
| https://dysnix.com/blog/solana-node-providers | Provider roundup | Processed. [articles/solana-node-providers.md](articles/solana-node-providers.md) |
| https://dysnix.com/blog/solana-infrastructure-providers | Provider roundup; search snippet mentions Firedancer and Alpenglow | Discovered, not body-scraped |
| https://dysnix.com/blog/solana-trading-bot-guide | Trading-bot infra; snippet mentions a free Start plan | Discovered, not body-scraped |
| https://dysnix.com/blog/solana-rpc-node-infrastructure | Self-hosted node cost | Discovered, not body-scraped |
| https://dysnix.com/blog/how-to-build-low-latency-infrastructure-for-solana-ai-agents | Latency / Yellowstone | Discovered, not body-scraped |
| https://dysnix.com/blog/how-to-build-an-ai-agent-on-solana | AI agents | Discovered, not processed (off the execution path) |
| https://dysnix.com/blog/high-frequency-trading-infrastructure | Generic HFT | Discovered, not processed |
| https://dysnix.com/blog/dysnix-roadmap-mev-projects | MEV roadmap, 2023 body | Processed. [articles/dysnix-roadmap-mev-projects.md](articles/dysnix-roadmap-mev-projects.md) |
| https://dysnix.com/blog/kolibrio-case-study | Simulation latency case | Discovered via search, not processed |
| https://dysnix.com/blog/top-solana-sniper-bot | Sniper-bot marketing | Discovered, not processed. Not used as a build guide |
| https://dysnix.com/hft-solana-trading-node | Product page | Discovered in sitemap, not scraped |
| https://dysnix.com/dedicated-solana-nodes | Product page | Discovered, not scraped |
| https://dysnix.com/solana-validator-node | Validator product | Discovered, not scraped |
| https://dysnix.com/defi-infrastructure | DeFi hosting | Discovered, not scraped |
| https://dysnix.com/json-rpc-caching-proxy | Caching proxy product | Discovered, not scraped |

Blog pagination, category indexes, and on-site search were not exercised. `web-crawl` was unauthorized, and category paths are disallowed by robots.

## RPC Fast sitemap (Solana slice)

Sitemap lastmod on `https://rpcfast.com/` was **2026-12-07**. Pricing, Aperture, SWQoS, streaming, Quark, and the transaction simulator lastmods are **2026-12-03** to **2026-12-04**.

### Product and docs-like pages

| URL | Topic | Status |
| --- | --- | --- |
| https://rpcfast.com/pricing | Plans, CU, WebSocket caps, Beam, gRPC add-ons. Lastmod 2026-12-04 | Processed |
| https://rpcfast.com/solana-data-streaming | TxStream, ShredStream gRPC, Yellowstone. Lastmod 2026-12-04 | Processed |
| https://rpcfast.com/aperture-grpc | TxStream product. Lastmod 2026-12-04 | Processed |
| https://rpcfast.com/solana-swqos | SWQoS product | Discovered, not scraped (claims taken from the HFT article instead) |
| https://rpcfast.com/benchmarks | Benchmark index. Lastmod 2026-11-24 | Discovered, not scraped. Numbers below come from articles that cite this page |
| https://rpcfast.com/dedicated-solana-nodes | Dedicated nodes | Discovered, not scraped |
| https://rpcfast.com/solana-trading-node | Trading node | Discovered, not scraped |
| https://rpcfast.com/quark | DeFi query product | Discovered, not scraped |
| https://rpcfast.com/solana-transaction-simulator | Simulator | Discovered, not scraped |
| https://rpcfast.com/trading-infrastructure | Trading infra marketing | Discovered, not scraped |
| https://rpcfast.com/solana-rpc/for-mev and sibling `/solana-rpc/for-*` pages | Vertical landing pages | Inventoried from sitemap, not scraped |

### RPC Fast articles (selected)

Processed:

- https://rpcfast.com/blog/shredstream-vs-geyser-vs-standard-rpc — 2025-12-16, updated 2026-10-29
- https://rpcfast.com/blog/free-solana-rpc-endpoints — 2026-08-03, updated 2026-12-01. Author says prices scanned 2026-11-30. Body read through the comparison table and Ankr section

Processed in the 2026-12-08 continuation (per-article file under [articles/](articles/)):

- `jito-explained-bundles-tips-mev-solana`
- `how-to-improve-your-jito-bundle-landing-rate-on-solana`
- `integration-guide-jito-shreadstream-rust-typescript-go` (spelling “shreadstream” is the URL)
- `how-to-land-transactions-solana`, `solana-transaction-landing-rate`, `why-do-solana-transactions-get-dropped`, `solana-transaction-fees-explained`
- `solana-websocket-subscriptions`, `solana-swqos-staked-connections`, `solana-mev` (RPC Fast host, not the Dysnix MEV URL)

Digest scratch exists, and this pass did **not** write an article, for: `solana-liquidation-bot-guide`, `low-latency-solana-playbook-hft-traders`, `solana-trading-bot-guide`, `how-solana-ai-agents-capture-arbitrage-opportunities`, `solana-arbitrage-bot-setup`, `solana-same-block-execution-rpc-fast`, `track-solana-dex-pools-real-time-guide`, `solana-rpc-for-arbitrage`.

Discovered in the sitemap and **not** body-scraped (titles indicate topic):

- Jito: none of the three URLs above remain unread
- Landing: `how-a-solana-transaction-works`
- Streaming: `solana-data-streaming-guide`, `real-time-rpc-on-solana`, `aperture-grpc-explained`, `aperture-txstream-real-time-simulation`
- Latency: `doublezero-solana-private-fiber-latency`, `solana-trading-co-location-low-latency`, `network-infrastructure-for-low-latency-trading`, `how-infrastructure-impacts-high-frequency-trading` (`low-latency-solana-playbook-hft-traders` has digest scratch only)
- MEV / arb: `solana-mev-infrastructure`, `solana-rpc-for-mev`, `mev-bot` (`solana-mev` is processed; `solana-rpc-for-arbitrage` and `solana-arbitrage-bot-setup` have digest scratch only)
- Pricing / providers: `solana-rpc-pricing`, `rpc-node-providers-on-solana`, `helius-alternatives-solana`, `triton-one-alternatives-solana`, `quicknode-alternatives-solana`, `getblock-alternatives-solana`
- Products: `rpc-fast-beam`, `rpc-fast-beam-aperture-benchmarks`, `october-2026-rpc-fast-alpenglow-velocity-beam-updates` (`solana-swqos-staked-connections` is processed)
- Validators: `solana-validator-client-comparison-jito-firedancer-harmonic-rakurai`, `what-is-firedancer-solana-validator-client`, `alpenglow-solana-150ms-finality-explained`

Non-Solana RPC Fast URLs (BNB, Ethereum, Polygon, Base, Robinhood Chain, and similar) were counted in the sitemap fetch and left unread. They are out of scope except where a Solana article repeats a shared price.

## External references named inside processed articles

Not all of these were opened:

- Jito send docs: https://docs.jito.wtf/lowlatencytxnsend/ (opened via search)
- Jito ShredStream material and `mev-protos` (named, not cloned)
- Triton Yellowstone gRPC (named). RPC Fast client repo named on the Aperture page: `dysnix/aperture-grpc-client`, endpoint `aperture-txstream.rpcfast.com:443`, header `X-Token`. ShredStream gRPC host named as `solana-shredstream-grpc.rpcfast.com:443`
- Helius pricing and Sender docs (pricing opened via search)
- bloXroute OFR / BDN (vendor narrative only)
- The Block, March 2024, Jito mempool removal (cited by Dysnix, not re-fetched)
- Helius ecosystem report H1 2025 (cited for the $720M figure, not re-fetched)
- Equinix FR13, Frankfurt, as the published shared-infra site
- RPC Fast docs host `docs.rpcfast.com` linked from articles for ShredStream and benchmarks. **Not fetched this session**

## What was not fully crawled

- Dysnix blog pages beyond the processed set (most of the 118 posts are DevOps, cloud, MLOps, or company news).
- Dysnix blog pagination and category archives (robots disallows several category paths).
- RPC Fast blog posts still listed above as discovered-only, plus the eight digest-only slugs. The sitemap fetch contained on the order of 150 blog URLs. This continuation summarized twelve of the Solana-relevant ones. Non-Solana posts were not read.
- `docs.rpcfast.com`.
- Dashboards, checkout, terms, privacy, and disallowed simulator/mempool pages.
- GitHub source of Yellowstone, Jito protos, and `aperture-grpc-client` (named, not cloned).
- Live rate-limit probes against any RPC. No keys were used. No transactions were sent.
