# How to improve Jito bundle landing rate (RPC Fast)

**Tags:** `Jito`, `Tx Landing`, `ShredStream`, `Yellowstone gRPC`

**Source:** https://rpcfast.com/blog/how-to-improve-your-jito-bundle-landing-rate-on-solana  
**Author:** Maksym Bogdan. **Published:** 2026-07-13. **Updated:** 2026-09-07. **Retrieved:** 2026-12-08.  
Summary only. Same author and product as [jito-explained-bundles-tips-mev-solana.md](jito-explained-bundles-tips-mev-solana.md). Repeating a claim here is not a second measurement.

## What the article argues

Landing rate is submitted bundles that execute, and it should be split into three failure buckets: auction loss (tip too low), timing miss (late or wrong leader), and execution revert (atomic bundle dies on one bad assertion). The article says a single blended percentage hides which lever to move.

Tips are described as a first-price sealed bid: you pay what you bid. It says competitive bids sit at 50–70% of expected profit and must move with live block telemetry, leader history, and time of day. Priority fees and tips are both budgeted for bundle work. Routing is parallel across regions and relays, with the leader schedule used to prefer the closer region. It recommends pre-building and pre-signing in the previous slot and firing at the slot boundary.

Ingestion advice is ShredStream (50–200 ms versus Turbine), Yellowstone gRPC, and `processed` reads. Before submit: `simulateBundle`, account assertions because an uncled block can unbundle and rebroadcast transactions outside atomicity, and a compute-unit limit taken from simulation rather than a padded maximum.

Metrics it wants tracked separately: overall landing rate, auction-loss rate, revert rate, timing-miss rate, tip per landed bundle, detect-to-submit latency.

## Numbers

The 95% stake, 60% tip-share, 50–70% profit, and 50–200 ms ShredStream figures are copied from the Jito explainer. Class: **unverified**, and not independent. No new landing-rate table appears on this page. The close is a sales pitch for dedicated bare metal and SWQoS.

## Mapping onto SOLANA-HFT

Splitting landing failures by cause is a reasonable observability idea. This repo already treats a bundle id as not profit and records landings in optional Prometheus metrics. Copying their numeric thresholds is **rejected**. See [RECOMMENDATIONS_FOR_SOLANA_HFT.md](../RECOMMENDATIONS_FOR_SOLANA_HFT.md).

`processed` as the quote commitment stays **rejected**. ShredStream, Yellowstone, and extra relays stay **future-only**. Simulation before submit and compute limits taken from simulation are **approved** because they already match the executor. Dynamic tips must stay computed, not a hardcoded percent of profit.

The “uncled block unbundles the tip” warning is a vendor risk note. It was not checked against Jito source in this pass. Do not change tip placement from this paragraph alone.

No code blocks were in the scraped body. The “tip estimator” section describes the idea (sample recent tips, cap by profit) without a formula we could reimplement.
