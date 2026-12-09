# Performance benchmarks

**Tags:** `Benchmarks`, `RPC`, `ShredStream`, `TxStream`

Every number here is **someone else’s**. This session did not run a latency test, a landing test, or a Solana node. Class is **unverified** unless a row says the method was at least fully described.

Retrieval **2026-12-08**.

## Aperture / shred race (best-described test)

Published on https://rpcfast.com/aperture-grpc and https://rpcfast.com/solana-data-streaming, and repeated in Dysnix MEV and HFT posts.

| Item | Reported value |
| --- | --- |
| Date | 2026-08-25 |
| Duration | ~3 minutes |
| Observers | 1 |
| Clock | Local receive time |
| Filter | One account filter |
| Population | Signatures delivered by **both** feeds |
| TxStream vs Yellowstone | TxStream first 99.8% of 103,073; median lead 5.02 ms; p95 17.08 ms |
| TxStream vs ShredStream gRPC | 49.1% / 50.9% of 58,688; ShredStream median lead 30 µs on the Aperture page |
| ShredStream vs Yellowstone | Streaming page also says ShredStream first 99.9%, median 4.82 ms, p95 16.04 ms, same 58,688 |
| Coverage | TxStream 99.9%, Yellowstone 100%, ShredStream 56.9% (lookup tables not resolved by the collector) |
| Simulation add-on | +791 µs median, 1.62 ms p90 for the full payload; status match “about 95%” |

How to read it: shred-derived feeds beat **their** Yellowstone on this filter by a few milliseconds, not by a slot. TxStream and raw entries are a tie. Coverage favors the decoder that resolves lookup tables. One afternoon, one filter, one city (Frankfurt is where they say streams are served). It does not measure quote correctness, revert rate, or profit.

## Beam landing (small sample)

| Item | Reported value |
| --- | --- |
| Paths | Beam vs “standard RPC” |
| Runs | 20 per path |
| Result | All landed |
| Average | 330 ms vs 457 ms |
| P90 | 589 ms vs 1,065 ms |

Source: MEV article and the provider comparison, citing RPC Fast benchmarks. The MEV article says neither Helius nor Jito publishes a landing rate, and that 20 runs is a small sample. There is no congestion split, no leader region, no transaction size, no tip. A 100% land rate means the test did not observe drops.

## Other figures without a method block

| Claim | Where | Why it is weak |
| --- | --- | --- |
| WebSocket 150–300 ms behind the event | HFT article | No trace |
| Yellowstone 50–100 ms faster than WebSocket | HFT article | No trace; conflicts in scale with the 5 ms shred-vs-Geyser test |
| ShredStream 120 ms average / 270 ms p99 vs Yellowstone, 185k txs | S13 | Different experiment from the August 25 race; page not opened |
| Slot subscribe first on 66% of 257 slots, other lead 6–11 ms | HFT article | Opponent unnamed in the fetched text |
| Sub-4 ms dedicated RPC, 99% landing, propagation under 100 ms | HFT article | Slogan |
| Kolibrio “simulation under 1 ms” | Dysnix nav / search snippet | Case page not read |
| PancakeSwap “62.5× faster ping” | Dysnix nav | Unrelated chain, not read |
| Mizar gRPC “fastest way to get live data” | Customer quote | Opinion |
| 5–10× colocation gain | MEV article | “Internal benchmarks” |
| SWQoS 83% first-block vs sub-40% without | HFT article | No table |

## What this repo already measures

`README.md` lists Prometheus metrics for cycles, opportunities, simulations, submissions, landings, failures, priority fee, and profit, bound with `METRICS_BIND`. `docs/20-phase-e-performance-engineering.md` is the in-repo performance note. Those are the numbers that describe this bot. Blog milliseconds do not replace them.

## Rule

Do not copy a vendor percentile into a timeout, a tip, or a health check. If a threshold is needed, measure it on the configured endpoint and record the command, the host, the slot, and the sample size in `docs/`.
