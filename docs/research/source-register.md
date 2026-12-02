# Source Register

Revalidate current revisions before implementation.

## Meteora
- DLMM formulas (bin price Q64.64, constant-sum bin liquidity, base + variable dynamic fee with MAX_FEE_RATE 10%, rounding rules): https://docs.meteora.ag/core-products/dlmm/formulas
- DLMM developer guide: https://github.com/MeteoraAg/docs/tree/main/developer-guides/dlmm
- Rust library integration: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- SDK repository: https://github.com/MeteoraAg/dlmm-sdk
- Rust library integration: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- Accounts: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/program/accounts.mdx
- Instructions: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/program/instructions.mdx
- TypeScript reference: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/typescript-sdk/reference.mdx

## Kamino
- KLend program: https://github.com/Kamino-Finance/klend
- Flash loans (single-transaction borrow/repay, borrow_instruction_index semantics): https://kamino.com/docs/build/tutorials/borrow/flash-loans

## Solana Transaction v1 (SIMD-0385 / SIMD-0296)
- Versioned transaction formats, v1 wire format, no-ALT rule, inline-address and transaction-config semantics: https://solana.com/docs/core/transactions/versioned-transactions
- Current transaction size and runtime limits: https://solana.com/docs/core/constants-reference
- Transaction v1 proposal: https://github.com/solana-foundation/solana-improvement-documents/blob/main/proposals/0385-transaction-v1.md
- Larger transaction sizes activation and QUIC framing: https://solana.com/vi/upgrades/larger-transaction-sizes

## Meteora DAMM v2
- SDK repository: https://github.com/MeteoraAg/damm-v2-sdk
- SDK fee/curve reference: https://github.com/MeteoraAg/meteora-sdk-skill/blob/main/meteora-sdks/references/damm-v2.md
- Pin the SDK release and on-chain program source separately; DAMM v2 is not interchangeable with DAMM v1.

## Raydium CPMM
- CPMM fee model (trade fee, protocol/fund shares, optional creator fee and input/output-side modes): https://docs.raydium.io/products/cpmm/fees
- Constant-product swap math and fee accounting: https://github.com/raydium-io/raydium-docs-v1/blob/main/algorithms/constant-product.mdx
- CPMM program repository: https://github.com/raydium-io/raydium-cp-swap

## Raydium CLMM
- CLMM program repository: https://github.com/raydium-io/raydium-clmm
- CLMM math and tick model: https://github.com/raydium-io/raydium-docs-v1/blob/main/products/clmm/math.mdx
- Concentrated-liquidity derivations: https://github.com/raydium-io/raydium-docs-v1/blob/main/algorithms/clmm-math.mdx

## Solana JSON-RPC WebSocket
- WebSocket PubSub protocol, request/notification format and subscription methods: https://solana.com/docs/rpc/websocket
- accountSubscribe parameters, base64 encoding and context-slot notification structure: https://solana.com/docs/rpc/websocket/accountsubscribe
- Agave v2.1 PubsubClient implementation (one client supports multiple event subscriptions): https://github.com/anza-xyz/agave/blob/v2.1.0/pubsub-client/src/nonblocking/pubsub_client.rs
- Solana provider selection and recovery guidance: https://solana.com/docs/rpc/providers

## Jito
- Jito bundles and low-latency transaction send: https://docs.jito.wtf/lowlatencytxnsend
- Jito-Solana txv1 bundle/BAM packet-ingest issue and converter history: https://github.com/jito-foundation/jito-solana/issues/1452
- Jito-Solana source commit that raises relayer/BAM packet conversion to the v1 4,096-byte ceiling: https://github.com/jito-foundation/jito-solana/commit/c7afa26bf1b9e13c76101a8120405a60e3ee75b5
- Official BAM DBI transport, allowlisting, per-version size limits and landing checks: https://bam.dev/docs/bam/dbi/
- BAM DBI launch and Block Engine forwarding architecture: https://bam.dev/blog/introducing-bams-direct-bundle-ingest/
- Open-source Rust DBI JSON-RPC reference client (version detection, 1,232/4,096 limits, base64, x-jito-auth, no redirects): https://github.com/jito-labs/bam-dbi/blob/master/json-rpc/src/lib.rs

## Source hierarchy
1. Deployed program behavior and official source, where public.
2. Official IDL/SDK at pinned commit.
3. Official docs and changelog.
4. Independent implementations/research.
5. Forums and social posts are leads only.

## Pin record
Protocol / cluster / program ID / SDK repository / commit SHA / IDL hash / Rust crate version / Solana SDK version / Anchor version / capture slot / reviewer / date.

## Research cautions
Meteora Rust commons documents account decoding, PDA/bin-array helpers,
exact-in/exact-out quotes, Token-2022 helpers and tests. Public DLMM guide
notes the on-chain program source is not publicly open-sourced there. SDK
behavior evolves; never build against unpinned main.

Solana JSON-RPC account subscriptions are not a replayable event log. A
reconnect restores subscriptions, not missed history; the application must
reconcile the tracked account set using confirmed HTTP RPC before trading
resumes.

## Solana finalized settlement and transaction metadata
- `getSignatureStatuses` recent-cache/history behavior and confirmationStatus fields: https://solana.com/docs/rpc/http/getsignaturestatuses
- `getTransaction` metadata (`meta.fee`, `preBalances`, `postBalances`, `preTokenBalances`, `postTokenBalances`) and V1 `maxSupportedTransactionVersion`: https://solana.com/docs/rpc/http/gettransaction
- Confirmation/finality semantics and expiry/retry behavior: https://solana.com/docs/advanced/confirmation
- Jito `getBundleStatuses` response includes transaction signatures; bundle receipt alone is not proof of landing: https://docs.jito.wtf/lowlatencytxnsend/


## Solana runtime performance and transaction landing (Phase E)
- Transaction pipeline stages and Agave source references: https://solana.com/developers/docs/core/transactions/transaction-pipeline
- Transaction landing guidance (fresh blockhash, priority fee, measured CU limit, retries/idempotency): https://solana.com/developers/docs/tools/transaction-landing
- Transaction fee structure and scheduler priority-cost formula: https://solana.com/developers/docs/core/fees/fee-structure
- Transaction v1 compute-budget semantics: https://solana.com/developers/docs/core/fees/compute-budget
- Yellowstone Geyser gRPC open-source implementation: https://github.com/rpcpool/yellowstone-grpc
- Jito low-latency transaction submission, tips and bundle landing semantics: https://docs.jito.wtf/lowlatencytxnsend/
- Jito bundle status and DBI routes: https://docs.jito.wtf/bundles/

Performance notes: optimize measured CPU work and end-to-end landing probability,
not only local quote throughput. Do not transplant legacy Compute Budget
instructions into Transaction v1; use the v1 message config semantics. A
Jito `bundle_id` is receipt/correlation metadata, not proof of landing.

- Criterion.rs statistical microbenchmarking: https://github.com/criterion-rs/criterion.rs
- Rust cargo-flamegraph profiling: https://github.com/flamegraph-rs/flamegraph
- Tokio Console async task/resource diagnostics: https://github.com/tokio-rs/console


## Meteora DLMM BinArray geometry and SDK helpers (Phase F)
- Official DLMM account model: 70 bins per BinArray; signed array index; inline bitmap range -512..=511; positive/negative bitmap extension: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/program/accounts.mdx
- Official Meteora Rust integration: `commons` account decoding, PDA helpers, `get_bin_array_pubkeys_for_swap`, `quote_exact_in`, and bitmap extension usage: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- Official TypeScript SDK reference: directional `getBinArrayForSwap`, exact-in quote, and `binArraysPubkey` transaction-builder requirements: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/typescript-sdk/reference.mdx

Phase F implementation policy: preserve the pinned Rust `commons` revision for quote/PDA/bitmap semantics; use four arrays as the default bounded directional selection count; derive actual capacity from initialized bitmap state and exact quote parity, never from a fixed count alone.
