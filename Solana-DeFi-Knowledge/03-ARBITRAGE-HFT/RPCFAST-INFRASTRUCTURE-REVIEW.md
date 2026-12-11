# RPCFast Infrastructure Review for SOLANA-HFT

**Reviewed:** 2026-12-11  
**Scope:** RPCFast as infrastructure for a Rust DLMM/Kamino arbitrage bot.

## What the supplied docs establish

RPCFast describes a Solana RPC SaaS platform aimed at dApps, DeFi, analytics and HFT. The Introduction describes Mainnet RPC, HTTPS and WebSocket endpoints, data-streaming products, BEAM/SWQoS, Aperture TxStream, simulation and other infrastructure services.

Getting Started documents app creation, an API key and HTTPS/WebSocket endpoints. The dashboard exposes traffic, methods, response time and usage statistics. Endpoint URLs and API keys are account-specific; never commit them to Git or this knowledge base.

The TxStream documentation explicitly describes TxStream as gRPC. It streams decoded transactions from a shred pipeline and supports account filters, optional ALT resolution, batching and optional real-time simulation.

**Architecture decision:** TxStream does not meet the user's WebSocket-only / no-gRPC requirement. Do not integrate it into the bot's primary feed unless the user explicitly changes that constraint. It is comparative research only.

## What can fit this bot

Treat RPCFast standard HTTPS + WSS as a candidate provider:
- HTTPS for bootstrap, recovery reads, blockhash, status and fee estimation where supported.
- WSS for accountSubscribe, programSubscribe, logsSubscribe and slotSubscribe where available.
- Keep a provider-neutral transport trait and a second endpoint option for failover.
- Normalize notifications into AccountUpdate { pubkey, owner, slot, data, receive_time, provider, decode_status }.
- Reconcile fork/slot semantics before publishing state; a later receive timestamp is not necessarily newer canonical state.
- Use WSS updates for the main data plane; do not poll HTTP in the quote hot path.

Do not assume standard WSS provides raw shreds, pre-replay data, Geyser protobufs or TxStream's delivery semantics. Verify methods, rate limits, connection caps and service-plan terms for the actual account.

## Relevant blog pages discovered

- https://rpcfast.com/blog/solana-node-cluster-magneta-labs
- https://rpcfast.com/blog/solana-rpc-fast-setup-for-bots-hft-mev
- https://rpcfast.com/blog/shredstream-vs-geyser-vs-standard-rpc
- https://rpcfast.com/blog/solana-rpc-node-full-guide
- https://rpcfast.com/blog/copy-trading-bot-case-study
- https://rpcfast.com/blog/solana-trading-bot-guide
- https://rpcfast.com/blog/solana-token-launch-trading-aperture-case-study

The TxStream documentation reports a provider benchmark dated 2026-08-25. In that specific matched-signature test, TxStream and ShredStream generally arrived ahead of Yellowstone; TxStream and ShredStream were nearly tied with each other. The page notes coverage differences related to ALT resolution in the collector. These results are not a general guarantee and do not compare standard WSS account notifications directly.

## Provider selection benchmark

Run a 24-hour shadow test in the actual server region:
- WSS notification delay versus slot/write version when available.
- p50/p95/p99 receive→decode and receive→snapshot.
- Missed-update detection through sampled HTTP reconciliation.
- Reconnect duration and subscription restoration completeness.
- Rate limits, disconnects and burst behavior.
- Same-slot completeness for DLMM pair, all bin arrays, bitmap extension, mints and Kamino reserve.
- Submit acceptance, signature status, landed slot and confirmation latency.
- Compare current provider and RPCFast with identical pubkeys, host and region.

Correctness and coverage are hard gates before latency ranking. A feed a few milliseconds faster but missing a required bin-array update is worse for this strategy.

## Excluded unless user changes architecture

- TxStream gRPC.
- Yellowstone gRPC.
- gRPC-only shred feeds.
- Any hidden gRPC ingestion dependency.

## Sources

- https://docs.rpcfast.com/rpc-fast-saas-solana/introduction
- https://docs.rpcfast.com/rpc-fast-saas-solana/getting-started
- https://docs.rpcfast.com/rpc-fast-saas-solana/data-streaming/txstream
- https://rpcfast.com/blog
- https://rpcfast.com/blog/solana-node-cluster-magneta-labs
- https://rpcfast.com/blog/solana-rpc-fast-setup-for-bots-hft-mev
- https://rpcfast.com/blog/shredstream-vs-geyser-vs-standard-rpc
- https://rpcfast.com/blog/solana-rpc-node-full-guide
- https://solana.com/docs/rpc/websocket


## Superseded review note — 2026-12-11

For current RPCFast product behavior, exact Quark filters, Beam tip requirements, WSS constraints and the SOLANA-HFT scanner comparison, use [RPCFAST-SOLANA-HFT-AND-QUARK.md](RPCFAST-SOLANA-HFT-AND-QUARK.md). This file is an earlier high-level review and is retained as historical context.
