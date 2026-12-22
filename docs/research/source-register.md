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
- Program repository: https://github.com/MeteoraAg/damm-v2
- SDK fee/curve reference: https://github.com/MeteoraAg/meteora-sdk-skill/blob/main/meteora-sdks/references/damm-v2.md
- Pin the SDK release and on-chain program source separately; DAMM v2 is not interchangeable with DAMM v1.
- Unique adapter pin is **unproven** as of 2026-12-20. Local `POOL_ACCOUNT_LEN` 1112 / `Pool::INIT_SPACE` 1104 matches both `5398b5c7c534de014091132da37c6478cce671a8` (release 0.2.5) and `ebaab5e3f2170e3a7e2ece2796b42e4acd2409ce` (main after 0.2.6 merge). `concentrated_liquidity.rs` exact-in formulas are the same at those two revisions. RateLimiter handling matches neither revision: 0.2.5 applies a volume limiter, 0.2.6 charges `cliff_fee_numerator`, and `arb-damm-v2` rejects the mode. Do not record a guessed SHA as the pin.

## Raydium CPMM
- Local authority index (read before editing the adapter): `docs/knowledge/protocols/raydium/README.md`. The in-repo 2026-12-15 docs mirror is `main-knowledge/knowledge/raydium`. When checked out beside this repo, the overlapping copy is `../solana-info/knowledge/raydium`.
- CPMM fee model (trade fee, protocol/fund shares, optional creator fee and input/output-side modes): https://docs.raydium.io/products/cpmm/fees
- Constant-product swap math and fee accounting: https://docs.raydium.io/products/algorithms/constant-product
- CPMM program repository: https://github.com/raydium-io/raydium-cp-swap

## Raydium CLMM
- CLMM program repository: https://github.com/raydium-io/raydium-clmm
- CLMM math and tick model: https://docs.raydium.io/products/clmm/math
- Concentrated-liquidity derivations: https://docs.raydium.io/products/algorithms/clmm-math

## Raydium fee-accounting references (official documentation source)
- Cross-product fee comparison (AMM v4 vs CPMM vs CLMM vs Stable AMM; denominators and splits): https://docs.raydium.io/reference/fee-comparison
- CPMM fee model (trade fee, protocol/fund sub-shares, independent creator fee, input/output-side modes): https://docs.raydium.io/products/cpmm/fees
- CPMM program instructions and account semantics: https://docs.raydium.io/products/cpmm/instructions
- CLMM per-step fee math (trade fee split into protocol, fund and LP portions): https://docs.raydium.io/products/clmm/math
- Stable AMM fee model (0.02% gross fee; 12% protocol / 88% LP; no fund or creator fee): https://docs.raydium.io/products/stable/fees
- Constant-product invariant and CPMM fee accounting: https://docs.raydium.io/products/algorithms/constant-product
- Program addresses (distinguish CLMM program prefix from a separate AMM product): https://docs.raydium.io/reference/program-addresses
- CPMM program repository: https://github.com/raydium-io/raydium-cp-swap

## Meteora quote and fee-accounting references
- DLMM Rust integration (exact-in quote fields, protocol fee, bin arrays, Token-2022): https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- DLMM program events (fee-on-input flags and fee component reconciliation): https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/program/events.mdx
- DAMM v2 Rust integration (`SwapResult2`, claiming/compounding/protocol/referral fee fields): https://github.com/MeteoraAg/docs/blob/main/developer-guides/damm-v2/rust-integration/library.mdx
- DAMM v2 swap events (authoritative executed amounts and included/excluded transfer-fee fields): https://github.com/MeteoraAg/docs/blob/main/developer-guides/damm-v2/program/events.mdx
- DAMM v2 fee and SDK behavior changes: https://github.com/MeteoraAg/docs/blob/main/developer-guides/damm-v2/changelog.mdx

## Fee-accounting implementation rules
- `ProtocolQuote::amount_out` is the net output actually received by the swapper; fees already reflected in that amount must not be deducted again from profit.
- `ProtocolQuote::fee` and `protocol_fee` are disjoint shares of the trading-fee total; `protocol_fee` is not additive to the gross trade fee. Creator fees are a separate CPMM fee bucket and can be charged on input or output.
- Token-2022 transfer fees are separate from protocol trading fees and must be recorded in their actual input/output mint. For each adapter, verify whether its quote API already returns output after transfer fees before deriving ledger amounts.
- DAMM v2 quote results distinguish claiming, compounding, protocol and optional referral fees. This adapter aggregates claiming + compounding into `ProtocolQuote::fee` (the non-protocol share), stores protocol separately, and does not currently request a referral account; referral-bearing quotes remain unsupported and must not be treated as fully modelled.
- Stable AMM is a separate Raydium product; `CAMMC...` is the CLMM program-address prefix, not a separate `CAMM` product/adapter.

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

## 2026-12-04 — current SDK and economics references

- Solana official Rust SDK catalog: https://solana.com/developers/docs/clients/official/rust
- Solana transaction versions and size: https://solana.com/developers/docs/core/transactions
- Solana fee structure and v1 priority-fee semantics: https://solana.com/developers/docs/core/fees/fee-structure
- Meteora official DLMM Rust integration: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- Orca Rust SDK 8.0.0 manifest and Solana 3.x dependency: https://docs.rs/crate/orca_whirlpools/8.0.0/source/Cargo.toml.orig
- Orca low-level client 8.0.0 manifest: https://docs.rs/crate/orca_whirlpools_client/8.0.0/source/Cargo.toml.orig
- Orca math crate used by this workspace, no Solana SDK dependency: https://docs.rs/orca_whirlpools_core/2.1.1/orca_whirlpools_core/
- Orca tick-array PDA seeds: https://docs.rs/orca_whirlpools_client/latest/src/orca_whirlpools_client/pda/tick_array.rs.html
- Orca `swap_v2` accounts: https://docs.rs/orca_whirlpools_client/latest/src/orca_whirlpools_client/generated/instructions/swap_v2.rs.html
- Pump.fun public IDL and buy/sell account lists: https://github.com/pump-fun/pump-public-docs
- Two-pool optimal size maximizes cycle output minus repayment and costs, not first-hop output: https://github.com/Alizerin-Jeff/analytic-arbitrage and https://deepwiki.com/paco0x/amm-arbitrageur/2.1-mathematical-model
- Arbitrageur net profit is hop output minus flash repayment and fixed costs: https://arxiv.org/abs/2606.23070
- Raydium official repositories: https://github.com/raydium-io
- Jito bundles: https://docs.jito.wtf/bundles/
- Jito low-latency send, minimum tip, and tip floor: https://docs.jito.wtf/lowlatencytxnsend/

## Raydium AMM v4
- Legacy AMM v4 program repository: https://github.com/raydium-io/raydium-amm

## 2026-12-04 ? multi-DEX discovery and event-driven quote refresh

- Solana getMultipleAccounts: one response carries a shared context slot; request limit is 100 accounts. Use one call per exact route snapshot and reject oversized account closures instead of combining independent calls: https://solana.com/docs/rpc/http/getmultipleaccounts
- Solana accountSubscribe: notifications include the bank context slot. Notifications are per-account updates, not an atomic multi-account snapshot: https://solana.com/docs/rpc/websocket/accountsubscribe
- Meteora DLMM Rust integration: discover direction-specific bin arrays, decode bitmap extensions, and quote exact-in against pool/bin/mint/Clock state including Token-2022 fees: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- Jito bundle semantics: up to five sequential transactions, atomic all-or-none landing, simulation before auction, and bid competitiveness based on fees/tips: https://docs.jito.wtf/bundles/
- Open-source Solana indexer pattern: reconnect with backoff, resubscribe, then reconcile missed state/history rather than assuming PubSub replays updates: https://github.com/tributary-so/soltrace
- Open-source arbitrage architecture reference: account-cache-driven local quote evaluation, route fan-out, and fresh pre-execution quote checks: https://github.com/sanyo4ever/solana-arb-bot. This is an architecture reference only; its Yellowstone gRPC path is not adopted because this project requires WebSocket-only ingestion.
- General WebSocket multiplexing/reconnect reference: bounded event handling, connection health and subscription restoration: https://github.com/foonetic/solana-multiplexer

Implementation decisions:
- REST protocol APIs are discovery indexes only. Pool/reserve candidates must be decoded from on-chain snapshots and checked against the configured program owner, mints, vault/token programs, pool status, and flash-loan state before quote use.
- Immediately after subscribing, reconcile every selected route once to close the initial quote-to-subscribe race. Later WebSocket updates mark affected routes dirty; the scanner refreshes a coherent route snapshot through one HTTP getMultipleAccounts call. The WebSocket event slot is never substituted for a route-wide snapshot slot.
- After reconnect, re-evaluate every tracked route because subscriptions restore intent but do not replay missed account changes.
- Never publish a positive net-profit result while priority fee, Jito tip, or fee denomination conversion is unknown. Report a modeled estimate separately and require transaction simulation before execution.


## 2026-12-04 — dynamic-fee CLMM, multi-batch snapshots, persistent scanner and Devnet

- Raydium CLMM on-chain implementation: DynamicFeeInfo validation, filter/decay reference update, volatility accumulator, tick-spacing-bounded swap walk, and dynamic fee-rate calculation: https://github.com/raydium-io/raydium-clmm
- Raydium SDK V2 source for CLMM pool decoding and quote behavior: https://github.com/raydium-io/raydium-sdk-V2
- Solana getMultipleAccounts RPC: maximum 100 accounts per call and response context slot: https://solana.com/docs/rpc/http/getmultipleaccounts
- Solana simulateTransaction RPC: signature verification can be disabled for unsigned simulation and recent blockhash replacement is supported: https://solana.com/docs/rpc/http/simulatetransaction
- Solana accountSubscribe WebSocket: per-account notifications and bank context: https://solana.com/docs/rpc/websocket/accountsubscribe
- Solana Devnet cluster and public endpoints: https://solana.com/docs/references/clusters
- Raydium official CLMM/CPMM deployments and SDKs: https://github.com/raydium-io/raydium-clmm and https://github.com/raydium-io/raydium-sdk-V2
- Meteora official DLMM documentation and Rust integration: https://docs.meteora.ag/ and https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- Kamino kLend program and reserve account definitions: https://github.com/Kamino-Finance/klend

Implementation decisions:
- Dynamic Raydium CLMM fees are recalculated at every tick-spacing boundary using the pool's volatility accumulator and Clock timestamp; a static surcharge approximation is not accepted.
- Quote dependency closures over 100 accounts are split into concurrent getMultipleAccounts batches of at most 100 including Clock. All returned context slots must be exactly equal or the whole snapshot is retried/rejected.
- WebSocket subscriptions are sharded across independent connections; the former global 400-account cap is removed. Provider-specific limits remain operational configuration, not a silently incomplete route result.
- The scanner runs indefinitely with periodic inventory refresh and incremental route registration when SCAN_WATCH_SECONDS=0.
- Devnet discovery uses filtered getProgramAccounts plus on-chain decode/owner checks. The Meteora Devnet Data API is not trusted as an inventory source until its rows pass on-chain validation.
- Optional simulation builds an unsigned v1 flash-loan/N-swap message (2-hop or compose_multi_hop_flash_arb) and calls simulateTransaction only. It never signs or submits a transaction; a funded Devnet payer and pre-existing loan/mid token accounts are required.


## Dynamic-fee boundary parity correction (2026-12-04)

- Raydium CLMM math reference: https://docs.raydium.io/products/clmm/math
- Raydium on-chain swap state and dynamic-fee tests: https://github.com/raydium-io/raydium-clmm/blob/master/programs/amm/src/instructions/swap.rs

The SDK V2 and on-chain implementations use strict `<` comparisons: no change while elapsed time is less than filter_period; reduction applies from equality with filter_period up to (but excluding) decay_period; reset applies at equality with decay_period and thereafter. The 2026-12-15 page `products/clmm/fees` uses `>=` on both boundaries; that page does not replace the pinned program. The local port and regression test assert both equality boundaries and the interior windows. This is source-level alignment, not a claim that live pool/amount quote parity or Devnet price parity has been completed.
### Raydium SDK V2 ? CLMM quote and dynamic-fee reference

- Repository: https://github.com/raydium-io/raydium-sdk-V2
- Pinned source revision reviewed: 44d856ae7cfd2a25fa3b62724a564502978d7589
- Reference files: src/raydium/clmm/libraries/pool.ts, src/raydium/clmm/libraries/swapMath.ts, and src/raydium/clmm/libraries/swapSimulator.ts
- Cross-checks: dynamic-fee activation fields (reserved padding ignored), strict filter/decay time boundaries, volatility accumulator update/cap, tick-spacing index transitions, spacing-bounded sqrt-price and ceil-rounded quadratic dynamic fee.
- The Rust dynamic-fee unit tests cover these source-level semantics. A live pool/amount differential run against SDK V2 remains a release gate; source parity is not a substitute for live quote parity.


## 2026-12-04 — Discovery and Flash Sizing design references

- Meteora official Rust integration: directional BinArray discovery, bitmap extension handling, exact-in/exact-out quote, Token-2022 transfer fees, and integration tests: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- Meteora official SDK source repository and Rust `commons` tests: https://github.com/MeteoraAg/dlmm-sdk
- Raydium SDK V2 CLMM quote/pool implementation: https://github.com/raydium-io/raydium-sdk-V2
- Raydium CLMM program source for Tick Array traversal and liquidity transitions: https://github.com/raydium-io/raydium-clmm
- Raydium CLMM account/instruction/remaining-account documentation: https://docs.raydium.io/products/clmm
- Orca Whirlpools open-source Rust SDK and client/core separation: https://github.com/orca-so/whirlpools
- Orca Rust swap implementation and TickArray quote path: https://github.com/orca-so/whirlpools/blob/main/rust-sdk/whirlpool/src/swap.rs
- Jupiter Swap API routing/transaction-build separation: https://github.com/jup-ag/docs/tree/main/swap

Research use:
- Meteora is the protocol-specific reference for DLMM bins, bitmaps, dynamic fees, and Token-2022 handling.
- Raydium is the protocol-specific reference for CLMM tick traversal, dynamic fee behavior, and SDK differential quotes.
- Orca is a design reference for separating core quote math, client decoding, account discovery, and instruction construction; its PDAs/math must not be transplanted into Raydium.
- Jupiter is a route/transaction-boundary reference, not a replacement for local snapshots, Kamino flash-loan composition, or protocol adapters in this repository.
- All external repositories must be checked for license, version pinning, account-layout changes, and exact quote parity before copying implementation code.
\n\nLicense gate (2026-12-21): Orca upstream LICENSE — https://github.com/orca-so/whirlpools/blob/main/LICENSE. The current license is non-standard and includes restrictions on commercial/competitor use; the HFT adapter is disabled pending written permission. This source is a license check only, not an authorization to use the SDK.\n