# Free infrastructure options

**Tags:** `Free tier`, `Pricing`, `RPC`, `WebSocket`

Retrieval date for every figure in this file: **2026-12-08**, unless the row quotes an older scan date. Prices move. The checkout page wins over this note.

## Genuinely free versus a trial

| Offer | Kind | Limit that matters here | Source |
| --- | --- | --- | --- |
| Solana public cluster HTTP/WS | Free, no key, no SLA | S14 says 100 requests / 10s / IP and “not for production”, author check 2026-11-30. **Not re-fetched** from Solana docs this session | Vendor citation only |
| RPC Fast Start | **$0, no card**, ongoing until the CU cap, then it pauses | 1.5M CU/month, **15** RPC rps, **3** WebSocket subscriptions, Beam **1 tx/s**, **50 GB** bandwidth, shared Frankfurt. `getProgramAccounts` 1 rps. No Yellowstone, TxStream, or ShredStream | https://rpcfast.com/pricing |
| RPC Fast stream trial | **Trial**, 1 hour, no card, limited count per product | Temporary gRPC. Not a tier | Same page, FAQ |
| Helius Free | **$0** | 1M credits, 10 RPC rps, 1 `sendTransaction`/s, 5 WebSocket connections × 1,000 subs, standard WSS, devnet gRPC only, no mainnet gRPC, no shreds, no staked send | Helius pricing and rate-limit docs, search 2026-12-08 |
| QuickNode “free” in Dysnix’s October and November tables | Described as a **one-month trial** (10M credits, 15 rps) | Expires. Not a permanent free tier in those articles | S9, S14. Not re-opened on quicknode.com |
| Triton in S14 | Prepaid **$50**, then $0.08/GB in that table | Not free | Unverified beyond the article |

Paid plans are listed in [RPC_FAST_PRODUCT_ANALYSIS.md](RPC_FAST_PRODUCT_ANALYSIS.md) so the boundary is visible. They are not recommendations.

## Why the RPC Fast free tier does not run this bot

The ingestion working set is many accounts per route (DLMM pair, bin arrays, bitmap, vaults, mints, Kamino reserve, second pool). Three WebSocket subscriptions are below that set. Beam at 1 tx/s is a send cap, not an account feed. 1.5M CU can disappear on `getProgramAccounts` discovery or on simulation. The tier is a reasonable **dev key** for occasional HTTP reads. It is not the production PubSub path.

Helius Free has a much larger subscription count and a smaller credit bucket, and streaming bytes are metered. It could theoretically hold more `accountSubscribe`s until credits run out. That is still a third-party meter, with no SLA in the free column, and it is **not** adopted by this repository. Config already takes `WS_URL` from the environment. Leave the choice to the operator.

## Public endpoint

Fine for a short devnet smoke test if the test respects 429s. Wrong for shadow soak, discovery scans, or anything that must fail closed in a controlled way. This repo’s CI note (`docs/GITHUB_ACTIONS.md`) already limits devnet WebSocket smoke to clock-style checks without mainnet keys. Keep that boundary.

## What is free and actually matches the design

- Jito’s default block-engine send path: no API key for the default 1 rps/IP/region (`docs.jito.wtf`, 2026-12-08). You still pay the **tip** and base fees in SOL. That is protocol cost, not an RPC subscription.
- Local simulation and integer quotes: no vendor.
- A self-hosted RPC is “free” of SaaS fees and expensive in hardware and operations. The Dysnix self-host article was not read. Do not quote their €4,200/month teaser (search snippet only) as a fact.

## Do not

- Treat a 1-hour gRPC trial as approval to depend on gRPC.
- Put a free key’s URL in git.
- Enable `ENABLE_LIVE_SUBMIT` to “test landing” on a free sender.
