# RPCFast Documentation and Blog Review — Solana HFT

**Review date:** 2026-12-11  
**User supplied:** RPCFast Solana SaaS Introduction and RPCFast Blog index.  
**Scope:** Solana RPC, WebSocket, DeFi discovery, streaming, transaction delivery, HFT and MEV articles.

## 1. Executive verdict

RPCFast is potentially useful for three distinct tasks:
1. Standard HTTPS JSON-RPC and standard Solana WebSocket PubSub.
2. Quark accelerated, mint-filtered mainnet DeFi account discovery.
3. Optional Beam transaction delivery over HTTP or QUIC.

TxStream, ShredStream and Yellowstone streaming are gRPC products. They do not meet this project's default WebSocket-only constraint. Do not mix data streaming and transaction sending into one provider decision.

## 2. Standard RPC and WebSocket

RPCFast's connection guide publishes a Frankfurt / Equinix FR13 Mainnet endpoint:
- HTTPS JSON-RPC: https://solana-rpc.rpcfast.com/?api_key=<API_KEY>
- WebSocket PubSub: wss://solana-rpc.rpcfast.com/?api_key=<API_KEY>

It says HTTP uses standard Solana JSON-RPC 2.0 and WebSocket uses standard Solana PubSub. It documents API key authentication via api_key query parameter or X-Token header. For a non-browser Rust client, X-Token avoids placing the key in the URL; redact all credentials in logs and keep them in environment/secret storage.

The dedicated WebSockets page currently says "Coming soon" and links to Solana's official WebSocket docs. Therefore, treat the connection guide as the actual method-level contract and independently test accountSubscribe, programSubscribe, logsSubscribe and slotSubscribe on the actual plan.

RPCFast documents its node location as Frankfurt, Equinix FR13. Latency depends on where the bot host runs; benchmark from the actual VPS region. Do not assume Egypt or another region is close enough without measuring.

## 3. Quark: relevant to the DLMM discovery bottleneck

Quark is RPCFast's custom Mainnet Beta account index for eligible getProgramAccounts / getProgramAccountsPaginated requests. It keeps the standard Solana account response shape; no separate SDK API is needed.

### Exact Meteora DLMM LbPair shape

- Program: LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo
- Account: LbPair
- Account size: 904 bytes (including discriminator)
- Discriminator: 6XZoLajBWVJ at offset 0
- Token X mint: 32-byte memcmp at offset 88
- Token Y mint: 32-byte memcmp at offset 120
- One or both mint filters are required for Quark acceleration.
- Optional dataSize 904 and discriminator filters are supported.
- General accelerated compact index page size: up to 1,000 accounts per page.

Common Quark requirements:
- Mainnet Beta only.
- encoding must be explicitly base64.
- filters must be non-empty.
- supported commitment: processed, confirmed or finalized.
- filters must use standard dataSize/memcmp shapes.
- dataSlice, withContext and minContextSlot are documented as supported.
- The docs say confirmed queries are served from the finalized view; processed is the freshest view. Use processed for fresh discovery only with explicit fork/staleness handling.

### Important mismatch with the current SOLANA-HFT scanner

Current apps/bot/src/scanner/scan_multi/discovery.rs builds broad getProgramAccounts filters using only:
- discriminator memcmp at offset 0;
- DataSize;
- base64 encoding;
- confirmed commitment.

It does not add the LbPair mint memcmp at offset 88 or 120. That query will not match Quark's documented accelerated DLMM shape. The broad full-program scan remains on the normal RPC path.

Recommended optional Quark strategy:
1. Maintain a known mint universe from the bot's token/reserve inventory.
2. For each candidate mint, query LbPair by offset 88 and offset 120, with dataSize 904 and discriminator.
3. Dedupe pair addresses because a pool may be returned by both token-side queries.
4. Paginate with the opaque pagination key; do not assume one page is complete.
5. Hydrate all candidate LbPairs, vaults, active BinArrays, bitmap extension and mint accounts using bounded getMultipleAccounts batches.
6. Verify owner, discriminator, size, mint pair and PDA relationships locally.
7. Store context slot and provider provenance; reject mixed or stale snapshots.

This is a targeted discovery accelerator, not an all-pools indexer. Without a known mint universe, a broad all-LbPair query is not accelerated by the documented shape.

### Kamino caveat

The Quark eligible-account table includes Kamino Lending Obligation (dataSize 3344). It does not establish that Kamino Reserve accounts are accelerated. Do not infer reserve-query acceleration from the general "Kamino Lending" label. Keep reserve discovery on a verified supported query/inventory path until RPCFast confirms a Reserve filter shape.

### Devnet caveat

Quark is documented for Mainnet Beta. It does not fix a failing Devnet getProgramAccounts request. For Devnet, keep the filtered on-chain discovery path and fix endpoint, request shape, rate limits and retry behavior independently.

## 4. RPCFast streaming products

RPCFast's Data Access Options page says it does not expose direct UDP shred ingestion to end users. Its specialized streaming products are:
- TxStream gRPC: decoded transaction protobufs, server-side filters, optional ALT resolution and real-time simulation.
- ShredStream gRPC: reconstructed Solana Entries, client-side parsing/filtering.
- Yellowstone gRPC: post-replay Geyser updates with accounts, transactions, blocks, slots and metadata.

These are all gRPC. They are explicitly excluded from this project's default feed.

The standard WebSocket PubSub remains the compatible option for the user's constraint. It is not equivalent to raw shreds or write-version-rich Geyser updates.

## 5. Beam transaction delivery

Beam is separate from the data feed:
- HTTP endpoint: https://beam.rpcfast.com
- QUIC endpoint: beam.rpcfast.com:9900
- Tip/provider score feeds are standard WebSocket URLs.
- HTTP methods include sendTransaction, sendBundle, simulateTransaction and simulateAndSendTransaction.
- QUIC methods include sendTransaction, sendTransactionFast, simulateTransaction and simulateAndSendTransaction.
- Rust client: beam-quic-client.
- Routes may include SWQoS-backed validators, Jito Block Engine and other providers.

Beam requires a valid provider-specific tip transfer in every submitted transaction; it does not inject the tip automatically. It recommends rotating tip accounts. sendTransactionFast skips Beam-side tip validation for latency, but the transaction still needs the provider's tip instruction.

Do not confuse:
- Solana priority fee;
- direct Jito tip;
- Beam provider tip.

They are distinct ledger entries unless the selected Beam provider route explicitly maps one to the other. The current SOLANA-HFT code already has Jito submission logic. Beam should be tested as a separate optional transport, not blindly added alongside Jito. Compare landing rate, p50/p95/p99 latency, tip cost, failed-send behavior and provider policy first.

The Beam QUIC path is QUIC, not gRPC, so it is technically compatible with the no-gRPC rule. It still requires a new transport integration and account-specific provider tip handling. The HTTP path is the simpler initial experiment.

## 6. Benchmarks and blog findings

The RPCFast Performance and Benchmarking docs report a gRPC comparison from 2026-08-25:
- Three-minute local receive-time comparison.
- Matched transaction signatures and one account-include filter.
- TxStream vs ShredStream first-arrival share: 49.1% vs 50.9% (nearly tied).
- Both shred-derived feeds beat Yellowstone in more than 99.8% of matched races in that particular test.
- The docs also publish median and p95 lead times.
These are provider-reported gRPC benchmark results, not a measurement of standard WSS account notification latency or of this bot's account coverage.

The 2026-12-07 update log reports TxStream simulation accuracy of 99.6% for success/reverted outcome and 88.5% for all transaction data. This is a vendor's own simulation metric and applies to TxStream, not to the bot's exact DLMM+Kamino transaction.

The blog's Magneta Labs case study describes a high-availability dedicated Solana node cluster, bandwidth/RAM requirements, Kubernetes orchestration and monitoring. It is infrastructure reliability material, not a controlled HFT transaction-landing benchmark.

The bot/HFT/MEV setup article recommends combining targeted JSON-RPC reads, live streaming and delivery paths, and tracking landing-rate/latency percentiles. Its gRPC recommendations are excluded by this project's architecture rule.

The ShredStream-vs-Geyser-vs-standard-RPC article explains the different pipeline stages. Its shred and Geyser products are gRPC-only; standard WebSocket is the compatible data source here.

## 7. Pricing and operational limits

RPCFast pricing is productized separately:
- Every account starts with standard RPC, WebSockets and 1 tx/sec Beam.
- Paid Beam sender steps and the sendBundle add-on have separate costs.
- Yellowstone, TxStream and ShredStream are separately priced gRPC products.
- Plans and quotas change; verify the live dashboard before committing.

Do not buy a gRPC stream for this project while the no-gRPC constraint stands. Evaluate the standard RPC + WSS + Quark fit first. The free 1 tx/sec Beam rate is a development cap, not a production HFT submission rate.

## 8. Recommended deployment/use

Phase A — discovery:
- Trial RPCFast HTTPS on mainnet using Quark's DLMM LbPair mint filters.
- Compare targeted query response time, result completeness, CU/quotas and pagination with the current provider.
- Do not use Quark for Devnet or assume it accelerates broad no-mint scans.

Phase B — account feed:
- Subscribe via standard WSS to the exact account dependency set.
- Measure completeness and p50/p95/p99 update delay against the current provider.
- Keep HTTP recovery reads off the quote hot path.
- Rebuild the same-slot snapshot after disconnect before resuming quotes.

Phase C — sending:
- Keep the current Jito path as baseline.
- Test Beam HTTP separately using its provider tip and cost ledger.
- Only consider Beam QUIC after HTTP results justify the additional client.
- Do not send the same transaction blindly through multiple providers after ambiguous timeouts; reconcile signature/blockhash status first.

## 9. Pages reviewed

### Official docs
- https://docs.rpcfast.com/rpc-fast-saas-solana/introduction
- https://docs.rpcfast.com/rpc-fast-saas-solana/getting-started
- https://docs.rpcfast.com/rpc-fast-saas-solana/solana-rpc-methods/connecting-to-solana-rpc
- https://docs.rpcfast.com/rpc-fast-saas-solana/data-streaming/websockets
- https://docs.rpcfast.com/rpc-fast-saas-solana/data-streaming/data-access-options
- https://docs.rpcfast.com/rpc-fast-saas-solana/data-streaming/txstream
- https://docs.rpcfast.com/rpc-fast-saas-solana/sending-transactions
- https://docs.rpcfast.com/rpc-fast-saas-solana/sending-transactions/swqos
- https://docs.rpcfast.com/rpc-fast-saas-solana/sending-transactions/rpc-fast-beam-beta
- https://docs.rpcfast.com/rpc-fast-saas-solana/performance-and-benchmarking
- https://docs.rpcfast.com/rpc-fast-saas-solana/pricing-and-bundles
- https://docs.rpcfast.com/rpc-fast-saas-solana/update-log
- https://docs.rpcfast.com/rpc-fast-saas-solana/solana-rpc-methods/defi-queries-acceleration

### Blog articles prioritized
- https://rpcfast.com/blog/solana-rpc-fast-setup-for-bots-hft-mev
- https://rpcfast.com/blog/solana-node-cluster-magneta-labs
- https://rpcfast.com/blog/shredstream-vs-geyser-vs-standard-rpc
- https://rpcfast.com/blog/copy-trading-bot-case-study
- https://rpcfast.com/blog/low-latency-solana-playbook-hft-traders
- https://rpcfast.com/blog/how-to-land-transactions-solana
- https://rpcfast.com/blog/solana-transaction-landing-rate
- https://rpcfast.com/blog/how-to-improve-your-jito-bundle-landing-rate-on-solana
- https://rpcfast.com/blog/solana-arbitrage-bot-setup
- https://rpcfast.com/blog/solana-data-streaming-guide
- https://rpcfast.com/blog/solana-200ms-slots-trading-bot-tuning
- https://rpcfast.com/blog/aperture-txstream-real-time-simulation
- https://rpcfast.com/blog/integration-guide-jito-shreadstream-rust-typescript-go

The blog index was mapped; the articles above were selected because they are relevant to Solana RPC/HFT/MEV. Unrelated EVM and general marketing articles are not treated as technical evidence.


### Correct mint-query construction

For a candidate mint M when the other side is not known, issue two independent indexed queries:
- LbPair where token X mint at offset 88 equals M.
- LbPair where token Y mint at offset 120 equals M.

Union and deduplicate the pool addresses. Do **not** put the same mint into both offsets in one query unless searching for a same-mint pair. If both sides are known (mint X and mint Y), one query can include offset 88 = mint X and offset 120 = mint Y. Keep the 904-byte DataSize and discriminator filters, base64 encoding and opaque pagination cursor. The current scanner's no-mint broad scan is not accelerated by Quark.

Rust filter shape (illustrative; use the workspace's pinned Solana SDK types):

```rust
let filters = vec![
    RpcFilterType::DataSize(904),
    RpcFilterType::Memcmp(Memcmp::new_base58_encoded(0, &LB_PAIR_DISC)),
    RpcFilterType::Memcmp(Memcmp::new_base58_encoded(88, mint.as_ref())),
];
// Run a second query with offset 120 for the same mint, then union/dedupe.
```


### Runtime-path distinction

The function discover_devnet_inventory in apps/bot/src/scanner/scan_multi/discovery.rs is the Devnet inventory path; Quark cannot accelerate it because Quark is Mainnet Beta only. The standalone apps/bot/examples/scan.rs performs a broad LbPair scan using discriminator + dataSize + dataSlice, without mint memcmp, so that example also does not match Quark's accelerated shape. The documented mainnet runtime uses a prebuilt/validated inventory path. A proper Quark integration should therefore be an optional mainnet inventory-builder mode seeded by a known mint universe, not a change to the Devnet discovery function and not an unconditional broad full-program scan.
