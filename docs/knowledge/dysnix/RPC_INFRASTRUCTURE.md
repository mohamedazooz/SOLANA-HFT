# RPC infrastructure

**Tags:** `RPC`, `WebSocket`, `Yellowstone gRPC`

Retrieved **2026-12-08** unless a row says otherwise.

## Roles

| Role | What it is | Who operates it in the Dysnix story |
| --- | --- | --- |
| JSON-RPC HTTP | Request/response: accounts, blockhash, simulation, `sendTransaction` | Any RPC, including a public cluster endpoint |
| JSON-RPC WebSocket | Subscriptions: accounts, slots, logs, signatures | Same node, different socket. See [WEBSOCKET_AND_STREAMING.md](WEBSOCKET_AND_STREAMING.md) |
| Yellowstone gRPC | Geyser plugin stream after replay | Triton implementation, resold by many RPC vendors. [YELLOWSTONE_GRPC.md](YELLOWSTONE_GRPC.md) |
| Shred / TxStream | Bytes before or without full replay | Jito ShredStream or a vendor decoder. [SHREDS_AND_LOW_LATENCY.md](SHREDS_AND_LOW_LATENCY.md) |
| Block engine | Bundle auction toward Jito-Solana leaders | Jito, not an RPC |
| Beam | RPC Fast’s sender: one call fanned across partner paths, SWQoS, and Jito | Paid above 1 tx/s. Not a Solana protocol |
| Dedicated RPC | One machine, no neighbor CU cap | Dysnix / RPC Fast sales |

Protocol crates in this repo must not own any of these clients.

## Shared SaaS versus dedicated

RPC Fast’s pricing page (S10) describes shared infrastructure in **Frankfurt, Equinix FR13**, and enterprise dedicated nodes in US, EU, or Asia with custom plugins. The HFT article adds London and New York, and datacenter names OVH, Latitude, Equinix, and TeraSwitch, plus CPU models AMD EPYC Turin 9005 or Genoa 9354 and 512 GB–1.5 TB RAM. Those hardware lines are **vendor provisioning claims**. See [HARDWARE_AND_DEPLOYMENT.md](HARDWARE_AND_DEPLOYMENT.md).

Dedicated nodes are sold as having no SaaS rate limit and as including Yellowstone, Aperture, and ShredStream “at no extra cost” on the shreds article (S13). The pricing page instead sells streams as paid add-ons on shared plans. Both can be true if they describe different products. They are not interchangeable quotes.

## Methods and limits that matter to this bot

From the pricing page FAQ, free accounts may call `getProgramAccounts`, `getTokenAccountsByOwner`, `getTokenAccountsByDelegate`, and `getTokenLargestAccounts`, with `getProgramAccounts` limited to **1 request/second**. Paid accounts get the “full route.” This bot’s hot path is not `getProgramAccounts`. Discovery must stay bounded either way. Do not put a full program scan on a free key.

CU overage on paid accounts is printed as **$5 per 1M CU**. Free accounts **pause** at 1.5M CU until the next period or an upgrade. Unused CU does not roll over. Velocity and Aperture bundles are printed as unlimited CU. Bandwidth on **paid** plans is unlimited; the free plan lists **50 GB**.

gRPC counting rule on that FAQ: one connection is one stream; several filters on that connection still count as one; another connection counts again.

## Compute units and priority fees (article, check against Solana docs before coding)

The HFT article states:

- Base fee **5,000 lamports per signature**, paid by the first signer.
- Priority fee = compute-unit **limit** × compute-unit **price** (micro-lamports), so the requested limit is what you pay for, not the units actually used.
- Default request of 200,000 CU per instruction and 1.4M CU per transaction is the wrong limit for a small swap.
- `getRecentPrioritizationFees` reflects recent landed fees (the article says the last 150 blocks).

The fee **formula** matches the conversion this repo still uses: percentile of `getRecentPrioritizationFees` (micro-lamports per CU), then `ceil(price × CU limit / 1_000_000)`. On Transaction v1 that result is written as a **total lamport** priority fee; ComputeBudget instructions are no-ops for v1 resource accounting. Class: **partially verified** (mechanism matches this repo and long-standing Solana fee rules; the “150 blocks” window was not re-read from Solana docs because MCP failed).

The article’s claim that priority fees barely affect landing and that SWQoS dominates is **opinion plus an unnamed benchmark**. Keep both levers. This repo already sizes compute from simulation instead of the 1.4M default. That part is aligned and does not need a new provider.

## Public cluster endpoint

S14 says `api.mainnet.solana.com` allows 100 requests per 10 seconds per IP, 40 per method per 10 seconds, 40 concurrent connections, 100 MB per 30 seconds, and is not for production, checked by that author on **2026-11-30**. A web search on **2026-12-08** did **not** return that cluster page. It returned Solana Developer Platform rate limits, which are a different product. Class: **unverified this session**. Still do not point production ingestion at the public cluster. The repo’s own docs already say provider quotas must be measured and the feed must fail closed.

## Caching proxy

Dysnix lists a JSON-RPC caching proxy as a product (`https://dysnix.com/json-rpc-caching-proxy`). The page was not scraped. Do not put a cache in front of account reads used for quotes. A cached `getMultipleAccounts` can look healthy and be stale. This repo’s recovery path already refuses to mix providers inside one snapshot.

## Geographic note

Frankfurt is a reasonable European region because Jito documents a block-engine region there and RPC Fast says its shared streams are in FR13. It is not a requirement for this repository. The shadow VPS location is an operator choice. Co-location does not fix an incorrect commitment or a stale snapshot.
