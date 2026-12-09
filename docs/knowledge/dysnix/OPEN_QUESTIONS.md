# Open questions

**Tags:** `Claims`, `Pricing`, `RPC`, `Jito`

Unresolved after the 2026-12-08 pass. Do not invent answers in code or in later docs.

1. **Which RPC Fast price is live?** Pricing, streaming, and Aperture pages disagreed on 2026-12-08, and older posts still say $499 and $249. Only the dashboard can settle this. We did not log in.
2. **What does the Velocity line on the pricing page mean?** The fetch showed “$1,482 billed every 3 months” in the monthly-equivalent slot. That might be $494/mo prepaid or $1,482/mo. The Aperture page’s $549 Velocity bundle makes it worse. Unresolved.
3. **Solana public RPC limits.** Is the cluster page still “100 requests per 10 seconds per IP” for `api.mainnet.solana.com`? The vendor said yes on 2026-11-30. This session’s search did not open that page. Solana MCP failed twice.
4. **SWQoS 80% and the Agave flags.** Confirm against current Agave docs before anyone writes a validator runbook. Not required for the WebSocket bot.
5. **Jito stake share in December 2026.** 92% is repeated by Dysnix and was not checked against a Jito or Solana stats page.
6. **Slot time.** Processed articles still use 400 ms. A sitemap title claims Alpenglow and 150 ms finality. The article was not read. This repo must not change commitment or slot-lag limits until an official slot-duration note is read.
7. **DoubleZero post.** https://rpcfast.com/blog/doublezero-solana-private-fiber-latency was not scraped.
8. **`docs.rpcfast.com`.** Linked for ShredStream and benchmarks. Not fetched. The benchmark method we have is only what the marketing pages repeated.
9. **Upstream Yellowstone `from_slot` and filter limits.** RPC Fast’s “10 pubkeys, 2 slices” rule may be their SaaS cap, not upstream. The GitHub tree was not cloned.
10. **Helius, QuickNode, Alchemy, Chainstack, Triton, Ankr, dRPC, Shyft, OrbitFlare, BlockPI.** Only Helius Free was re-checked via search snippets. Other free-tier cells in the RPC Fast article stay second-hand.
11. **Does `solana-rpc-for-mev` 301 to the MEV article on purpose?** WebFetch returned the same body. The sitemap lists both. Canonical tag was not extracted.
12. **ADR 0004 versus the stub worker.** The ADR says gRPC primary when healthy. The worker logs and idles. Which document should operators follow today? Code wins: WebSocket only, until a subscriber is actually linked and reviewed. The ADR is not implemented end-to-end.
13. **Transaction v1 and Jito packet size.** The repo routes v1 transactions above 1,232 bytes to DBI. Dysnix material we read does not mention that split. Confirm DBI docs before changing it. Not done here.
14. **Beam `mev_protect` and Jito `bundleOnly`.** Both are described as pre-inclusion privacy. We did not call either API. Trust and data-retention terms were not reviewed (robots disallows RPC Fast `/terms`).
15. **Context.dev coverage.** `web-map` and `web-crawl` stayed unauthorized after `mcp_auth`. A keyed Context account would be required to inventory the sites the way the task first described. Signup is optional: https://www.context.dev/signup?utm_source=mcp&utm_medium=keyless

No question above blocks the knowledge files. They block any future dependency or production-path change.

## Deferred — not required for arb MVP

Stopped **2026-12-08**. Same list as [RESEARCH_INDEX.md](RESEARCH_INDEX.md) (“Deferred — MVP complete”): remaining marketing and duplicate blog URLs, the eight digest scratches, unread product explainers (Alpenglow, Firedancer, DoubleZero, Beam posts), and `docs.rpcfast.com`. None of these are required to operate the current WebSocket, two-pool, Jito path.
