# RPC provider comparison

**Tags:** `RPC`, `Pricing`, `Free tier`, `Yellowstone gRPC`

Two layers: what Dysnix published, and what we re-checked on **2026-12-08**. Dysnix numbers from October 2026 are not “the market” in December.

## Dysnix comparison page

https://dysnix.com/blog/helius-vs-quicknode-vs-alchemy-vs-chainstack-vs-rpcfast  
Updated **2026-11-10**. Disclaimer: features and prices checked against official sources on **2026-10-27**. Performance numbers are attributed to their publishers. The Beam 330 ms vs 457 ms line is **not** a five-vendor shootout. The article says so. Class: **marketing** if that delta is used to rank Helius or QuickNode.

Their table’s own free row (October check): RPC Fast 1.5M CU and 15 rps; Helius 1M credits and 10 rps; QuickNode 10M credits as a **one-month trial**; Alchemy 30M CU; Chainstack 3M request units. Entry paid prices on that page (Focus $45, Helius Developer $49, QuickNode Build $49, Chainstack Growth $49, Alchemy PAYG) were **not** re-verified except Helius Free and RPC Fast’s December pricing page, which already moved (Focus printed at **$44** on 2026-12-08, not $45).

gRPC row on that page: RPC Fast Yellowstone from Stream at **$249**; Helius LaserStream mainnet from Business **$499**; QuickNode Yellowstone from Scale **$499**; Alchemy from **$75/TB**; Chainstack add-on from **$49**. Treat as **outdated** relative to RPC Fast’s own December pages, and **unverified** for the other four except where Helius rate-limit docs were opened.

## Helius re-check (search snippets, 2026-12-08)

https://www.helius.dev/pricing.md and https://www.helius.dev/docs/billing/rate-limits

| Item | Free plan in the snippet |
| --- | --- |
| Price | $0/month |
| Credits | 1M/month |
| RPC | 10 requests/s |
| DAS | 2/s |
| `sendTransaction` | 1/s |
| `getProgramAccounts` | 5/s |
| `sendBundle` | Not on Free |
| Staked connections | No |
| LaserStream gRPC | Devnet only |
| WebSocket | Standard LaserStream WSS, 5 connections, 1,000 subscriptions each |
| Shreds | Listed at $1,000 per month per IP, not included |

This agrees with Dysnix’s “Helius free is 1M credits and 10 rps” and disagrees with any implication that mainnet gRPC is free. Sender limits in the rate-limit doc are separate and tip-dependent. Do not fold Sender into “free RPC.”

## RPC Fast December page versus the October article

See [RPC_FAST_PRODUCT_ANALYSIS.md](RPC_FAST_PRODUCT_ANALYSIS.md). Short version: free tier shape (1.5M CU, 15 rps) is stable across the pages we read. Paid bundle dollars are not.

## Other providers in the free-endpoint article

https://rpcfast.com/blog/free-solana-rpc-endpoints (updated 2026-12-01, author scan **2026-11-30**) tabulates dRPC, Ankr, Alchemy, QuickNode, Chainstack, OrbitFlare, Shyft, Triton, and BlockPI. Those rows were **not** opened on each vendor’s site in this session, except the Helius overlap above. Class: **unverified competitor cells**. Useful as a lead list, not as a price quote.

Points that are safe to keep even if a cell is stale:

- A one-month QuickNode trial is not the same thing as a permanent $0 plan. The article says QuickNode’s free offer is a trial. Confirm before relying on it.
- Triton, in that table, is not a $0 tier: it says metered egress and a **$50** prepaid deposit. That is not free.
- The article’s author says no provider in the table gives **mainnet** gRPC on the free plan. Helius’s own pricing snippet matches that for Helius. We did not prove it for all eleven names.

## What to use for this repo

| Need | Prefer | Avoid |
| --- | --- | --- |
| Devnet WebSocket smoke and shadow reads | The endpoint the operator already configured; public devnet only for small tests | Hardcoding a vendor |
| Production account ingest | WebSocket on whatever URL is in config, with fallbacks and HTTP recovery | gRPC or shreds as a required path |
| Bundles | Jito block engine, documented protocol, tip from runtime | A commercial sender as a compile-time dependency |
| Comparing providers | A test from the same host: slot lag, subscribe delay, `sendTransaction` inclusion, p95 | Blog rankings |

No provider here is a required dependency. `AGENTS.md` forbids live submit and production key changes without human approval.
