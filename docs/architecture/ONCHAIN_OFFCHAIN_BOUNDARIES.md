# On-chain and off-chain boundaries

**Status date:** 2026-12-08. Decision for this repository: keep the searcher off-chain and call existing venue programs. Do not add a custom arbitrage program unless a human accepts a new ADR that names the exact check the venues cannot express.

This page does not approve paid RPC, Yellowstone as the production feed, ShredStream, TxStream, Beam, or `ENABLE_LIVE_SUBMIT`.

## Decision

| Choice | Status | Why |
| --- | --- | --- |
| Off-chain bot builds instructions for Kamino, Meteora DLMM, Raydium, DAMM v2, and SPL | **implemented** | `Cargo.toml` members. No `programs/` directory |
| Atomicity from one Transaction v1 (revert all instructions) and, when used, a Jito bundle of 1..=5 | **implemented** | `arb-tx`, `JitoBundleDispatcher`. Matches Solana CPI-in-one-transaction behavior and Jito’s published bundle cap |
| Custom on-chain arbitrage program | **rejected** for the current engine | Venues already enforce swap and loan rules. A second program adds upgrade authority, CU, account metas, and an audit surface without a check this repo cannot already put in `min_out` and the risk gate |
| On-chain “revert if output is short” helper program | **future** | Only if off-chain min-out cannot see a fee the program will charge. Needs an ADR, a program id, and a human deploy decision. Dysnix articles suggest it; that is not approval |
| Quote, discovery, and route search inside a program | **rejected** | AGENTS.md: quote engine does not reimplement DEX math; protocol crates do not own RPC. Doing the search on-chain would also burn CU on every leader slot for work the bot already does locally |

Solana documents the split this repo uses. A client builds a transaction of instructions. Programs compose with CPI. If any instruction fails, the transaction reverts ([Build DeFi on Solana](https://solana.com/developers/defi); [commitment and CPI notes](https://solana.com/developers/migrate-to-solana/complete-guide); both via Solana MCP 2026-12-08). The SDK’s own examples keep instruction types shared and put `RpcClient` on the client side ([`solana-transaction` docs in the SDK tree](https://github.com/anza-xyz/solana-sdk/blob/HEAD/transaction/src/lib.rs), same retrieval).

Jito’s bundle auction is an off-chain submit path: searchers send an ordered list to the Block Engine; a Jito leader runs them atomically in one slot or not at all ([Jito low-latency send](https://docs.jito.wtf/lowlatencytxnsend/), already source S15 here; restated by [Chainstack’s landing guide](https://docs.chainstack.com/docs/solana-how-to-land-transactions), Context.dev search 2026-12-08). Chainstack’s page also sells Warp and fan-out. Those products stay **future**. Fan-out is not approved.

A 2026 preprint snippet returned by search describes public arbitrage bots as an off-chain client that searches, with on-chain transactions as the fingerprint ([arXiv 2607.28424](https://arxiv.org/html/2607.28424)). That is one paper’s abstract, not a benchmark. A Bybit wiki sentence that “the program calls DEX programs via CPI” describes a possible shape; it is not evidence this repo should deploy one ([Bybit wiki](https://www.bybit.com/en/wiki/article/solana-arbitrage-strategies-bots-2025/)).

## Must stay off-chain

| Work | Where it lives | Must not move |
| --- | --- | --- |
| Pool discovery and the bounded working set | `apps/bot` scanner, inventory, `universe.rs` | Into a protocol crate, and not onto a paid Geyser filter without a human gate |
| WebSocket account, slot, and log subscriptions | `arb-ingestion` (`solana_client` PubSub). Sharding in `apps/bot/src/feed.rs` | Into `arb-meteora-dlmm`, `arb-raydium`, `arb-damm-v2`, `arb-kamino-klend`, or `arb-protocol-interface` |
| HTTP snapshots, blockhash, prioritization-fee samples, failover | `arb-provider`, `apps/bot` RPC bootstrap | Into protocol crates. Do not mix two RPC providers inside one snapshot |
| Integer quotes and bin or tick traversal | The adapter that owns the venue, using pinned SDK math where the crate already does (`commons` for DLMM) | Reimplemented in `arb-strategy`, `arb-executor`, or a new “quote engine” |
| Sizing, EV, risk, kill switch | `arb-strategy` (`optimizer`, `evaluation`, `risk`, `costs`). `arb-executor::loop_eval` calls those functions and does not contain DEX formulas | Into the executor as a second copy of DLMM math. Into an on-chain program |
| Transaction v1 seal, byte cap, signer policy | `arb-tx` | Address lookup tables on the v1 path (**rejected**). A v0+ALT design is **future** and needs an ADR |
| `simulateTransaction` of the sealed bytes | `arb-executor::Simulator` | Treated as inclusion. Simulation is a preflight ([`simulateTransaction`](https://solana.com/docs/rpc/http/simulatetransaction)) |
| Jito submit, tip floor, bundle status | `arb-executor` `JitoBundleDispatcher` (`ureq` HTTP) | A second relay (Beam, Astralane, Lil-JIT) without a human gate. Tip accounts copied into source. Non-zero tip under 1,000 lamports |
| Realized PnL | Journal then finalized `getTransaction` deltas in `apps/bot` | A `bundle_id` or a `processed` balance |

Checked integer and fixed-point math go through `arb-math` or the adapter’s own integer helpers. Execution decisions do not use `f32` / `f64`. **implemented** as a rule; Raydium keeps a local `u256` module inside `arb-raydium` because that adapter owns CLMM math. That is not a second quote engine.

## What the chain is for

The chain is the settlement and the constraint checker:

- Kamino decides whether the reserve can lend and what the origination fee is.
- The DEX program walks its own liquidity and charges its own fees. The off-chain quote is a prediction that must match or the instruction’s min-out fails the transaction.
- Token programs move balances. Token-2022 extensions the adapter does not understand are a reject, not a guess.
- The runtime gives atomicity, compute limits, and fee payment. It does not search for a two-pool cycle.

Meteora’s developer guide, already recorded in the protocol KB, says `lb_clmm` source is not open. Integration is IDL, SDK, and account data. Do not treat off-chain `commons` helpers as something to paste into a new on-chain program ([`docs/knowledge/protocols/meteora-dlmm/README.md`](../knowledge/protocols/meteora-dlmm/README.md)).

## When a custom program would make sense

All of these are **future**. None are scheduled.

| Trigger | Why a program might then be rational | Why it is not rational now |
| --- | --- | --- |
| A fee or rebate is only known inside a CPI the bot cannot bound with min-out | The program can assert net output and return the rest to the payer | Current adapters reject unknown fee inputs instead of guessing. Min-out is already on the composed swap |
| Account list exceeds Transaction v1 after every layout reduction | A program can CPI with a tighter account list, or a later ADR can adopt v0 and lookup tables | v1 and 4,096 bytes are the written envelope. ALTs on v1 are **rejected** |
| Several searcher transactions must share one on-chain state machine this repo owns | That is a product, not an adapter | This product is stateless search plus one atomic cycle |
| You need logic that must not be visible in the client | Obscurity is weak. The program binary is public once deployed | No such requirement is written |

Deploying that program would be a production change: program id, upgrade authority, buffer, and mainnet bytes. AGENTS.md forbids live submission and production infrastructure changes without explicit human approval. This document is not that approval.

## Feeds, and what this page does not approve

| Feed | Status |
| --- | --- |
| JSON-RPC WebSocket, confirmed, sharded, fail-closed, HTTP repair | **implemented** production account path |
| HTTP for snapshots, blockhash, simulation, submit | **implemented** |
| Yellowstone gRPC client behind `bot` feature `geyser` | **implemented** as optional code. **future** as a production account source. Default build: if `GRPC_ENDPOINT` is set, `run_grpc_loop` logs and does not connect (`apps/bot/src/yellowstone_grpc.rs`). `--features geyser` links `geyser_impl.rs` and can connect. ADR 0004 describes merge **if** both legs produce bytes. It does not replace WebSocket and it does not approve a paid endpoint |
| Shreds, ShredStream, TxStream | **future**. A shred is a read of pre-replay bytes. It is not a quote input for a multi-account route and it is not the Jito submit API |
| Beam and other paid senders | **future**. Vendor landing tables in the Dysnix notes are not evidence |

Vendor pages disagree with each other. Dysnix HFT articles often call WebSocket obsolete and name Geyser or shreds as primary. The same publisher’s WebSocket article assigns a bounded account set to PubSub. This repo follows the bounded-set reading and AGENTS.md rule 14. Replacing WebSocket because a benchmark table said so is **rejected**.

Helius writes that WebSockets are brittle and that Geyser is required for liquidations ([Helius streaming blog](https://www.helius.dev/blog/solana-data-streaming), Solana MCP 2026-12-08). That is a vendor post. QuickNode’s subscription guide says WebSockets fit a specific account set and gRPC fits operators who want to run more infrastructure ([QuickNode subscriptions](https://www.quicknode.com/docs/solana/subscriptions)). Neither page is a measurement of this bot. Kit’s subscription guide says production HTTP and WebSocket endpoints should be the same provider so the two transports do not disagree ([Solana Kit RPC subscriptions](https://www.solanakit.com/docs/guides/rpc-subscriptions)). That pairing matches this repo’s “one provider per snapshot” rule. **recommended** to keep.

## Human choices still open

1. Deploy a custom arbitrage or profit-assert program: **no** unless a new ADR names a check min-out cannot express.
2. Turn Yellowstone on in a production process: **no** until a human approves the endpoint, the bill, and the relationship to the WebSocket path. Compiling `--features geyser` in CI is not that approval.
3. Quote at `processed`: **no**.
4. Add a second transaction version with lookup tables: only with an ADR.
5. Enable live submit: only with the existing production gates, outside this document.
