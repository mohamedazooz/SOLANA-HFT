# Shreds and low-latency feeds

**Tags:** `ShredStream`, `Yellowstone gRPC`, `TxStream`, `RPC`

## Mechanism (neutral)

A Solana leader does not publish a finished block as one datagram. It emits **shreds** (erasure-coded pieces) and Turbine forwards them down a tree. A node several hops away sees a complete picture later than a node that receives shreds from the leader or from a relay next to the leader. Geyser/Yellowstone runs **after replay**, so it is later than the first shred that contains the transaction. Decoding shreds yourself means you see bytes earlier and you do not yet have executed balances, logs, or a commitment that the block will become canonical.

That ordering is **partially verified** against how Solana and Jito describe the pipeline. The millisecond gaps below are not.

## Products named by Dysnix / RPC Fast

| Feed | When | What you receive | Client work |
| --- | --- | --- | --- |
| Turbine + RPC WebSocket / HTTP | After propagation and replay | JSON account or block notifications | Low. This repo |
| Yellowstone | After replay | Filtered protobuf accounts, txs, slots | Medium |
| Jito ShredStream | As the leader produces shreds | Raw shreds or, on RPC Fast, a gRPC `SubscribeEntries` proxy | High if raw |
| RPC Fast ShredStream gRPC | Same shreds, their edge | Jito-compatible entry stream at `solana-shredstream-grpc.rpcfast.com:443`, header token | You decode and resolve lookup tables |
| Aperture TxStream | Shreds, decoded before replay | Filtered transactions, lookup tables when resolved, optional simulation | Low. You trust their decoder |
| bloXroute OFR | Their BDN | Shreds or a tx stream | Vendor client |

Streaming page limits, stated by RPC Fast: no direct UDP shred socket for end users; ShredStream gRPC does not replay gaps; a streamed transaction can fail, never confirm, or sit on a fork. TxStream’s pre-execution stream has no confirmed balances or final logs. Simulation is opt-in, claimed ~95% status match, median cost **791 µs** on their run, and can reorder the single stream relative to arrival.

Class for those product limits: **partially verified** as documentation of their API (we did not call it). Class for 95% and 791 µs: **unverified** performance.

## The benchmark they repeat

Stated on the Aperture page and the streaming page, and inside the MEV and HFT articles:

- One run, about three minutes, **2026-08-25**, one observer, local clock, one account filter.
- Only signatures present on both feeds.
- TxStream first versus Yellowstone in **99.8%** of **103,073** shared transactions. Median lead **5.02 ms**, p95 **17.08 ms**.
- Versus ShredStream gRPC: ShredStream first **50.9%**, TxStream **49.1%** of **58,688**. Median ShredStream lead **30 µs** when they compare that way on the Aperture page.
- Coverage in that run: TxStream 99.9%, Yellowstone 100%, ShredStream **56.9%** because the collector did not resolve lookup tables.

An older line in S13 says ShredStream improved Yellowstone arrival by **120 ms average** and about **270 ms** at p99 across **185k** transactions. That is a different experiment (shreds feeding the node that then serves Geyser, versus a decoded-tx race). Quoting both as “ShredStream is 120 ms faster” and “5 ms faster” without the setup is how the marketing number detaches from the method. Class: **unverified**, and **internally inconsistent** if the baselines are collapsed.

The HFT article also says shreds save **100–150 ms** or **hundreds of milliseconds**, while the measured race against Yellowstone is ~5 ms median. The large number is **marketing** relative to a distant public RPC. The 5 ms number is a **vendor microbenchmark** against their own Geyser. Neither is a reason to change this bot’s feed.

## DoubleZero

https://rpcfast.com/blog/doublezero-solana-private-fiber-latency is on the sitemap (lastmod on the blog URL in the sitemap fetch was 2026-11-11). The article was **not** read. Do not treat DoubleZero as reviewed, and do not add it as a dependency. Open question: whether any claim in that post contradicts the Turbine latency ranges in the HFT article.

## bloXroute

The HFT article says Jito beat bloXroute OFR in “our tests” as of summer 2025, and that OFR’s own early testing claimed 30–50 ms versus a local Geyser node and 100–200 ms versus public RPC. No dataset was attached in the fetched text. Class: **unverified**. The Mizar case study says the customer uses both ShredStream and OFR. That is a customer architecture, not a benchmark.

## Repo disposition

Shreds are a detection hint. Quotes in this repo need coherent **confirmed** account snapshots. A shred feed must not bypass `AccountStore` or the uncertainty flag. Future-only. Not approved for production ingestion.
