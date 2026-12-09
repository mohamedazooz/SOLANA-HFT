# Solana MEV notes (Dysnix)

**Tags:** `MEV`, `Jito`, `Yellowstone gRPC`, `ShredStream`, `Tx Landing`, `Beam`

Source: https://dysnix.com/blog/solana-mev-infrastructure  
Published and updated **2026-11-05**. Author Maksym Bohdan. The URL https://dysnix.com/blog/solana-rpc-for-mev returned the same article on 2026-12-08.

The author writes that RPC Fast is their product and that Beam numbers are their own benchmark. That sentence is the right frame for the rest.

## Architecture claims that match public Solana behavior

These are **partially verified**: the mechanism is standard, the article’s figures are not.

- A slot leader rotates on a schedule. Leaders are not in one building. Physical distance is a floor on submit latency.
- Solana does not expose a global public mempool the way pre-PBS Ethereum did. An RPC forwards a transaction toward the leader over QUIC. Pending bytes are not a queryable global pool.
- Jito bundles: up to five transactions, sequential, same slot, all-or-nothing. Confirmed against https://docs.jito.wtf/lowlatencytxnsend/ on 2026-12-08. See [JITO_AND_EXECUTION.md](JITO_AND_EXECUTION.md).
- Priority fee orders transactions the leader already has. It does not create a path into the leader. Stake-weighted QoS is about which QUIC peer may use reserved leader capacity. The article’s **80%** split is the figure it attributes to Solana docs. This session did **not** re-fetch that Solana page (MCP failed). Class: **unverified number**, plausible mechanism.
- Jito removed a pseudo-mempool in **March 2024** after sandwich abuse. The article cites The Block. That article was not re-fetched. Class: **unverified** here, widely repeated, do not treat as freshly checked.

## Figures that stay unverified

| Claim | Article | Class |
| --- | --- | --- |
| About $720M MEV revenue, Helius ecosystem report H1 2025, later “tracking higher” | Opening | Unverified. Report not opened |
| Jito Block Engine $4.7M fees in Q3 2025 | Opening | Unverified |
| ~92% of stake on the Jito-Solana client | Table and body | Unverified this session. The arbitrage article says 92–93% |
| TxStream median lead 5.02 ms, p95 17.08 ms, 99.8% of 103,073 matched txs, one 3-minute run on 2026-08-25 | Body, repeated on product pages | Vendor benchmark. Method is more honest than a bare “99.8%” headline. Not reproduced. See [PERFORMANCE_BENCHMARKS.md](PERFORMANCE_BENCHMARKS.md) |
| Beam 330 ms average vs 457 ms standard RPC, P90 589 vs 1,065, 20 runs, all landed | Comparison table | Author calls the sample small. Marketing if quoted without that caveat |
| Tips of 50–60% of expected profit | Ops section | Unverified |
| Colocation is 5–10× faster than a remote cloud VM | Geo section | Internal benchmark, no public trace |
| ShredStream is 50–200 ms ahead of Turbine | Shred section | Conflicts with the same author’s 5 ms median vs Yellowstone. Different baselines. Do not merge them into one number |

## Private routing versus “private mempool”

The useful distinction in the article:

- **Read side.** Shred or pre-replay streams show transactions early. They do not include final balances or logs. A transaction in that stream can fail or land on a fork.
- **Write side.** A path that hides the transaction until inclusion (`bundleOnly=true` on Jito send, or a vendor “mev_protect” mode). The provider still sees the bytes. After inclusion, shreds are public.

This repo’s submit path is Jito bundles through its own dispatcher, not a vendor protect-mode flag. Revert protection for a single transaction via `bundleOnly=true` is a Jito query parameter documented in S15. Using it is a future execution option, not an ingestion change.

## What this repo should not copy

- Running a sandwich. The article describes sandwiching as an attack. This workspace is atomic two-pool arbitrage with a flash loan. Do not add sandwich logic.
- Replacing WebSocket with ShredStream “because MEV requires it.” Future option only.
- Treating a free Start plan as an MEV feed. The same article’s Aperture upsell is a paid tier, and the dollar amount is inconsistent across pages.

## Mizar case (separate page)

https://dysnix.com/blog/mizar-dysnix-solana-nodes-case-study (2025-06-23, updated 2026-09-16) describes a customer that indexes DEX swaps with Yellowstone gRPC plus Jito ShredStream and bloXroute OFR, on a dedicated Solana RPC, with Grafana and a gRPC reverse proxy. Quotes are from Mizar’s CEO. Bandwidth “about 80 TB/month” and “Agave upgrade in about 30 minutes” are case-study claims, **unverified**. The architecture (dedicated RPC, separate analytics stream, HTTP methods for balances) is a reasonable split for an indexer. It is not the architecture of this bot, which keeps a bounded account set on WebSocket and uses HTTP only for snapshots and execution reads.
