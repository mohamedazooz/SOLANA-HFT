# RPC Fast product analysis

**Tags:** `RPC`, `Pricing`, `Free tier`, `TxStream`, `Beam`, `WebSocket`

RPC Fast is Dysnix’s Solana RPC product. Pages below were fetched **2026-12-08**. They do not agree on price. **Do not implement against these numbers.** If an operator buys anything, the dashboard at that moment is the contract. This file exists so agents do not cite a single blog price as current.

## Products (behavior)

| Product | Behavior they document | On the free Start plan |
| --- | --- | --- |
| JSON-RPC | HTTP methods, CU-metered | Yes, with the caps below. Four heavy account methods are shape-limited; `getProgramAccounts` 1 rps |
| WebSocket | Standard subscriptions. No `all` / `allWithVotes` on SaaS | **3** subscriptions |
| Beam | Send path across partners, SWQoS, and Jito. Modes `fastest` and `mev_protect`. App supplies the tip. Does not retry for you | **1 tx/s**. `sendBundle` is listed on paid bundles, not as a free bundle API |
| Yellowstone gRPC | Post-replay Geyser | No. 1-hour trial only |
| TxStream (Aperture) | Decoded pre-replay transactions, filters, optional simulation, batches up to 64. Endpoint they name: `aperture-txstream.rpcfast.com:443`, `X-Token`, client `dysnix/aperture-grpc-client` 0.6.1+ for simulation | No. Trial only |
| ShredStream gRPC | `SubscribeEntries`, host they name: `solana-shredstream-grpc.rpcfast.com:443` | No. Not in Stream/Velocity bundles on the streaming page; included in Aperture (5 streams) there |
| Quark, simulator, dedicated node, SWQoS page | Separate products in the sitemap | Not part of Start. Pages not fully read |

Shared streams: Frankfurt, Equinix FR13.

## Price table A — https://rpcfast.com/pricing

Printed as monthly, with a quarterly prepay (they say 10% off). “Monthly equivalent” lines were messy in the HTML for Velocity; the explicit monthly figures below are the ones the page stated in prose.

| Bundle | Monthly figure printed | CU | RPC rps | WS subs | Yellowstone | TxStream | ShredStream | Beam |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Free | $0 | 1.5M | 15 | 3 | — | — | — | 1 tx/s |
| Focus | $44 ($132 / quarter) | 12M | 50 | 20 | — | — | — | 4 tx/s |
| Stream | $314 ($942 / quarter) | 60M | 150 | 50 | 5 | — | — | 10 tx/s, sendBundle |
| Velocity | Page showed “$1,482 billed every 3 months” as the monthly-equivalent line (read that as ambiguous: either $1,482/mo or $494/mo) | Unlimited | 250 | 100 | 10 | 5 | — | 20 tx/s, sendBundle |
| Aperture | $629 ($1,887 / quarter) | Unlimited | 500 | 150 | 15 | 10, simulation included | 5 | 30 tx/s, sendBundle |

À la carte on the same page: Beam extra 10 tx/s **$45/mo**; Yellowstone **$269/mo**; TxStream **$314/mo**; ShredStream **$269/mo**; real-time simulation **+$179/mo**. Self-serve caps: Beam 100 tx/s, Yellowstone 50, TxStream 50, ShredStream 10. Overage **$5 / 1M CU** on paid accounts that have a CU cap. Free pauses at the cap.

## Price table B — product pages the same day

https://rpcfast.com/solana-data-streaming and https://rpcfast.com/aperture-grpc :

- Yellowstone from **$299** / 5 streams, +$75 per 5.
- TxStream from **$349** / 5, +$125 per 5. Simulation add-on **$199** (Aperture page) vs **$179** (pricing page).
- ShredStream from **$299** / 5.
- Beam +10 tx/s **$50** (streaming page) vs **$45** (pricing page).
- Velocity bundle cited as **$549** with 5 TxStream streams.
- Aperture bundle cited as **$699** with 10 TxStream streams and simulation.

## Price table C — older articles

| Page | Date context | Aperture or Stream price they used |
| --- | --- | --- |
| Arbitrage article, updated 2026-09-15 | Body | Aperture **$499/mo** |
| MEV article, 2026-11-05 | Body | Aperture **$499/mo**, dedicated from **$2,200/mo**, Yellowstone “one tier lower, on Stream” |
| Shreds article, updated 2026-10-29 | Body | Paid tiers **$49, $299, $399, $549**; dedicated from **$2,200**; Yellowstone “10 streams on Stream, 25 on Aperture” |
| Provider comparison, prices checked 2026-10-27 | Table | Yellowstone from Stream **$249**; Focus **$45** |

Dedicated “from $2,200/mo” appears in articles and was **not** on the shared pricing bundles. The dedicated-node page was not opened. Class: **unverified** for December 2026.

## How to classify this

- Free tier **shape** (0 dollars, 1.5M CU, 15 rps, 3 WS, 1 Beam tx/s, no gRPC): repeated often enough to treat as **partially verified** for 2026-12-08. Re-check before depending on it.
- Every paid dollar figure: **conflicting**. Class **outdated** as soon as you cite a page other than the one you just loaded. Do not average them.
- 1-hour stream access: a trial, not a free product.
- None of these products is a required dependency of SOLANA-HFT.

## Support and billing notes (pricing FAQ)

Failed payment: 3 retries, 2 days apart, then the account drops to Free and an old plan cannot be restored. Price protection, if the customer has it, runs until **2027-01-01**. Downgrades apply at period end. One gRPC connection equals one stream. Unused CU does not roll over. Paid bandwidth is unmetered; free bandwidth is 50 GB.

Those rules affect an operator’s key. They do not belong in Rust.
