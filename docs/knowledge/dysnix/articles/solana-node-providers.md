# Top Solana RPC node providers (Dysnix)

**Tags:** `RPC`, `Pricing`, `Free tier`, `Benchmarks`, `Hardware`

**Source:** https://dysnix.com/blog/solana-node-providers  
**Author:** Olha Diachuk. **Published:** 2026-01-25. **Updated:** 2026-09-16. **Retrieved:** 2026-12-08.  
Summary only. Comparison marketing. The page tells the reader to re-check benchmarks. This note does not rank providers.

## What the article argues

A buyer should pick by workload (indexing vs trading vs mixed), and should care about landing rate, SWQoS, latency, SLA, and add-on APIs more than a headline RPS number. Suggested production shape: a Solana-native staked RPC for writes, a multi-chain provider for resilience, a decentralized gateway (dRPC, Lava, Pocket) only as fallback, public RPC for dev only.

Providers named, with vendor adjectives and no method: RPC Fast, Helius, Triton One, QuickNode, Alchemy, Syndica, Chainstack, plus the gateways above. GenesysGo appears only in the latency table.

Latency table as printed (many SLA cells empty on the page):

| Provider | Latency printed |
| --- | --- |
| RPC Fast | 120–150 ms, SLA cell 99.99% |
| Triton One | 100–120 ms |
| Helius | 140 ms |
| QuickNode | 160 ms |
| Alchemy | 170 ms |
| Syndica | 180 ms |
| Chainstack | 190 ms |
| GenesysGo | 200+ ms |

Class: **marketing**. No sample, commitment, or region. Do not merge with other millisecond claims.

Commercial lines that conflict with the 2026-12-04 pricing pages already fetched:

- Free Start: about 1.5M compute units a month, no card. That CU ceiling matches the free-tier shape already recorded. The page still does not make Start a fit for this bot’s WebSocket working set.
- Ladder printed as Start, then Stream (Yellowstone), then Aperture at **$499/month** for ShredStream and TxStream. **Outdated** against the December pricing page ($629) and the Aperture product page. Same conflict as S7 and S6.
- Dedicated from about $2,200/month (RPC Fast) and $2,900–$3,800 (Triton). Dedicated page still not opened.
- Shared entry “from $49/month.” Conflicts with the December bundle names.

HFT box claims: up to 5× lower latency than shared RPC, 83% first-block inclusion, ShredStream included, plugin pack naming Jupiter, Raydium, and Geyser. Class: **marketing**. 65,000+ theoretical TPS and ~4,000–6,000 “real” TPS repeats a claim already rejected for capacity planning.

The only code-like fragment is the method name `getProgramAccounts` as an example of an indexing call Syndica says it accelerates. No client snippet.

## Mapping onto SOLANA-HFT

No provider from this list is approved as a new dependency. Discovery stays bounded HTTP. Ingestion stays WebSocket. Paid gRPC, ShredStream, and dedicated bare metal stay **future-only**.

Kubernetes is mentioned as a Dysnix scaling specialty. It is not a requirement for this bot.
