# Engineering experience (Dysnix / RPC Fast retrieval)

**Tags:** `Solana HFT`, `Architecture`, `Arbitrage`, `Jito`, `WebSocket`, `Tx Landing`, `Claims`

**Retrieval date:** 2026-12-08. This file records what this workspace learned from the pages already read. It is an engineering note for SOLANA-HFT. It is not a vendor recommendation and it does not authorize a production change.

**What was read.** Topic notes S5–S17, plus twelve per-article summaries S18–S29 in [articles/](articles/). Jito’s public send page (S15) and Helius pricing snippets (S16) were used as outside checks. Workspace behavior is S17: `Cargo.toml` members, `docs/03-live-data-and-websocket.md`, `docs/JITO_EXECUTION.md`, and `apps/bot/src/yellowstone_grpc.rs` as already mapped in [SOLANA_HFT_ARCHITECTURE.md](SOLANA_HFT_ARCHITECTURE.md).

**What was not read into an article file.** Eight digest scratches under `_sitemap_tmp/digests/` still have no `articles/<slug>.md`. Named unread URLs (Alpenglow, Firedancer, DoubleZero, Beam product posts, infrastructure-provider posts, and most of both sitemaps) are listed in [WEBSITE_INVENTORY.md](WEBSITE_INVENTORY.md). Solana MCP failed with `fetch failed` this session, so cluster rate limits and the SWQoS “80%” figure were not re-read from Solana docs. Prices below are claims printed on 2026-12-08, not a checkout.

Practical route map: [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md). Claim ledger: [OUTDATED_AND_UNVERIFIED_CLAIMS.md](OUTDATED_AND_UNVERIFIED_CLAIMS.md).

## 1. The arb / HFT loop

Vendor articles describe one loop: see pool accounts, find a two-leg (sometimes three-leg) gap, build an atomic transaction, land it in the leader’s slot, and lose only the fee if it reverts. The useful part of that description is the split between **late data** and **wrong math**. The Dysnix arbitrage article (S7, summarized in [SOLANA_ARBITRAGE.md](SOLANA_ARBITRAGE.md)) says most bots lose because the feed or the submit path is late. That matches how this repo is already factored. It does not match the tools they then prescribe.

| Stage | What this repo does | What the articles add that we keep | What we do not adopt |
| --- | --- | --- | --- |
| Discovery | Indexer or program scan, then on-chain verification. Bounded working set. Protocol crates do not open HTTP | Server-side account filters exist on Yellowstone. They would shrink a wide scan | Geyser as the discovery client. Future only |
| Quote | Adapter integer math. Meteora DLMM stays in `arb-meteora-dlmm` and the protocol KB | Venue names: Raydium, Orca, Meteora DLMM, Phoenix, PumpSwap | Jupiter as the quote engine. `processed` commitment. Copying DLMM formulas into this folder |
| Build | Transaction v1, 4,096-byte cap, no address lookup tables. Kamino borrow and repay in the same transaction | Simulate the sealed transaction before send. A priority fee does not glue two legs together; a bundle does | ALTs. An on-chain “revert if output is short” instruction (needs a program and an ADR) |
| Land | Jito bundles of 1..=5, tip floor 1,000 lamports, journal the signature before HTTP, treat `bundle_id` as receipt not profit | Count landing at **confirmed**, keep failures in the denominator, sample in the thousands | Beam, Astralane, Lil-JIT, multi-region fan-out, a 99% SLO, tip = 50–70% of profit |
| Risk | Risk gate, kill switch, daily loss, realized PnL from finalized deltas. Live submit off unless a human enables it | Failed simulation is a reason not to send | Encoding blog latency budgets (`<10 ms` stream, `<20 ms` search, `<30 ms` submit) as SLOs |

The author targets in [articles/jito-explained-bundles-tips-mev-solana.md](articles/jito-explained-bundles-tips-mev-solana.md) (detect `<50 ms`, search `<20 ms`, build `<10 ms`, simulate `<20 ms`, submit `<30 ms`) are slogans. No trace from this process was attached.

## 2. Feed choices and the repo stance

Three read paths show up across the articles. They are not interchangeable, and the pages disagree with each other about which one is mandatory.

| Feed | What the pages say | Stance in this repo |
| --- | --- | --- |
| JSON-RPC WebSocket (`accountSubscribe`, `slotSubscribe`) | [articles/solana-websocket-subscriptions.md](articles/solana-websocket-subscriptions.md) (S26) assigns a **bounded account set** to PubSub and only points at Yellowstone for chain-wide or ~50-program jobs. Other pages call WebSocket 100–300 ms slow and obsolete | **Production path.** Confirmed commitment. Sharded sockets. Fail closed on disconnect, overflow, or fork uncertainty, then HTTP `getMultipleAccounts`. Evidence: `docs/03-live-data-and-websocket.md`, `arb-ingestion`, `apps/bot`. Best-effort delivery (no replay cursor) is already treated as a limit, handled by snapshots |
| Yellowstone gRPC | Pushed account updates, server-side filters, `from_slot` replay. Often sold as the primary feed at `processed` | **Future option.** `spawn_grpc_worker` checks `GRPC_ENDPOINT` and does not connect. Account bytes still come from WebSocket. ADR 0004 describes a merge **if** a real `write_version` arrives. That ADR is not a linked subscriber |
| Shreds / ShredStream / TxStream | Pre-replay bytes. No final balances or logs. A transaction in that stream can fail or land on a fork. Lead times in the articles range from microseconds to “about two minutes” | **Future option.** A shred is a read path. It is not the bundle submit API. Do not quote a multi-account route off pre-replay bytes |

**Commitment.** S7 and the RPC Fast arbitrage digest (`_sitemap_tmp/digests/solana-arbitrage-bot-setup.txt`, not an article file) say quote at `processed` because a revert is cheap. This strategy reads several accounts that must not roll back independently. A processed notice can move one pool and not the other. Confirmed is a correctness choice. The digest’s “200 ms behind” and “38 ms / 96% landing / 18% revert” figures are vendor benchmarks on that scratch file. They were not reproduced, and that URL was not promoted to `articles/` in this pass.

**Snapshot rule that already matches the vendor’s better pages.** HTTP stays on bootstrap, gap recovery, blockhash, simulation, and submit. One provider per snapshot. Do not mix accounts from two RPCs into one quote view.

## 3. Jito, bundles, tips, landing

### Verified against Jito’s send docs (S15, 2026-12-08)

Checked at https://docs.jito.wtf/lowlatencytxnsend/ and already implemented:

- Up to **5** transactions, in order, atomic in **one slot**. One failure means none commit.
- Tip is a SOL transfer to an account from `getTipAccounts`. **Minimum 1,000 lamports.** The minimum can lose the auction. Fetch tip accounts at runtime. Do not hardcode the pubkeys.
- `sendBundle` returns a `bundle_id` when the engine **receives** the bundle. Inclusion is `getBundleStatuses`.
- Default limit **1 request/second/IP/region**. HTTP 429 above that. No auth key required for the default limit.
- `bundleOnly=true` on the engine’s `sendTransaction` path is revert protection for a **single** transaction. This dispatcher does not use that flag today.

This repo (`docs/JITO_EXECUTION.md`, `arb-tx`, `arb-executor`): `MAX_JITO_BUNDLE_TXS = 5`, reject a non-zero tip under `MIN_BUNDLE_TIP_LAMPORTS = 1_000`, Block Engine when each transaction is ≤ 1,232 bytes, configured Jito DBI when a v1 transaction is larger (up to 4,096). Signature is journaled before send. Dysnix pages we read do not document that DBI size split. Keep it.

### Vendor claims that stay unverified or conflicting

| Claim | Where | How to treat it |
| --- | --- | --- |
| Tip still paid when the bundle reverts | [articles/jito-explained-bundles-tips-mev-solana.md](articles/jito-explained-bundles-tips-mev-solana.md) | Conflicts with atomic failure, and with [articles/solana-mev.md](articles/solana-mev.md) (“only the fee is lost”). Keep the atomic reading until S15 is re-read for this sentence. Do not add a tip that is paid on a reverting route because one paragraph said so |
| Tips should be 50–70% of expected profit, or 0.001–0.1 SOL by “market mood” | S7, S18, S22, the RPC Fast arb digest | Unverified. Far above the 1,000-lamport floor. Do not hardcode |
| Jito-Solana stake is 95%+, or 92–93%, or 78% | S18, S6/S7, S22 | Three figures from the same vendor family. Not a sizing input |
| Bundle landing &lt;30% / 70–75% / 94% by tier, ~50,000 paired sends | S18 | Author calls the table illustrative |
| Beam 50 ms vs 457 ms, or 330 ms vs 457 ms, n=20, sometimes “100% landed” | [articles/solana-transaction-landing-rate.md](articles/solana-transaction-landing-rate.md), S6 | Same page that says measure with n ≥ 1,000 and keep failures in the denominator. The printed table misses its own rule |
| “Tip must be the last transaction” and rank by tip per CU | S18 | Not re-checked on S15 this pass. Vendor constraint until re-read |
| Fan-out to every Block Engine region, plus Astralane and Lil-JIT | S7, S18 | Jito’s limit is per IP **per region**, so extra regions are a real lever and a way to multiply 429s. Future only, with an explicit rate-limit design |
| ShredStream ~2 minutes ahead of Yellowstone | [articles/integration-guide-jito-shreadstream-rust-typescript-go.md](articles/integration-guide-jito-shreadstream-rust-typescript-go.md) | Conflicts with every millisecond claim on the sibling pages. The cited `docs.rpcfast.com` page was not opened |

Landing measurement we **do** keep, as a research rule only (no harness was added): confirmed commitment, parallel paths counted separately, at least 1,000 sends, failures stay in the denominator. A received bundle id is not profit. Realized PnL waits for finalized deltas (`docs/19-finalized-transaction-reconciliation.md`).

Priority fees and tips are different auctions. [articles/solana-transaction-fees-explained.md](articles/solana-transaction-fees-explained.md) and [articles/why-do-solana-transactions-get-dropped.md](articles/why-do-solana-transactions-get-dropped.md) both say a priority fee cannot hold two arb legs together. The local fee formula `ceil(price × limit / 1_000_000)` on the **requested** CU limit matches the design already described in this repo. Percentile bands and a 10% CU padding rule do not become constants.

SWQoS is a third failure mode: which QUIC peer may use reserved leader capacity. It does not order transactions the leader already has, and it is not a bundle. Vocabulary from [articles/solana-swqos-staked-connections.md](articles/solana-swqos-staked-connections.md) is useful. Turning SWQoS or Beam on is future only. The 80% TPU split was not re-read from Solana docs.

## 4. RPC and provider lessons for this bot

- **The free Start plan is a small RPC key, not this bot’s feed.** Published shape that stayed stable across pages: about 1.5M CU, 15 rps, no mainnet gRPC. WebSocket connection caps and subscription caps were not shown to be the same counter (S26 says 1 connection; an older note in this tree says 3 subscriptions). Either figure is below a sharded pool working set. See [FREE_INFRASTRUCTURE_OPTIONS.md](FREE_INFRASTRUCTURE_OPTIONS.md).
- **Paid prices on 2026-12-08 disagree with each other.** Aperture is printed as $499, $629, and $699 depending on the URL. TxStream’s plan is “Velocity” on some pages and “Stream” on others. Yellowstone stream counts and Beam step prices also conflict. Dashboard and invoice are the source of truth. Do not pick a number from a blog into config. Ledger: [OUTDATED_AND_UNVERIFIED_CLAIMS.md](OUTDATED_AND_UNVERIFIED_CLAIMS.md), [RPC_FAST_PRODUCT_ANALYSIS.md](RPC_FAST_PRODUCT_ANALYSIS.md).
- **Comparison tables are not independent benchmarks.** The same authors sell RPC Fast. Repetition of 99.8% or “sub-4 ms” across dysnix.com and rpcfast.com is one source. Helius Free, checked from Helius’s own pricing snippets (S16), is the outside data point we actually opened: $0, 1M credits, 10 RPC rps, 1 `sendTransaction`/s, no mainnet gRPC, standard WebSocket, 5 WebSocket connections. Shreds were listed at $1,000/month/IP and not on Free.
- **HTTP and WebSocket have different jobs.** Account notifications are WebSocket. Blockhash, simulation, and submit stay on the configured execution HTTP endpoint so simulation and send do not silently change provider (`docs/03-live-data-and-websocket.md`). `arb-provider` is health and failover for that HTTP role. It is not a second hot account feed.
- **A dedicated node, Equinix FR13, or bare-metal EPYC box is an operator choice, not a dependency to add from a case study.** The Mizar page (S8) describes an indexer with Yellowstone, ShredStream, and bloXroute. Bandwidth “80 TB/month” is a customer quote. This bot keeps a bounded account set.
- **Do not put RPC URLs, API tokens, or tip accounts in the repo.**

## 5. Pitfalls and contradictions

These are confirmed disagreements inside the retrieved set. Severity is “do not change the bot from the losing sentence.”

| Pitfall | Evidence | Impact |
| --- | --- | --- |
| “WebSocket is obsolete” vs “PubSub is correct for a narrow account set” | S7, S6, the RPC Fast arb digest, against S26 `solana-websocket-subscriptions` | Replacing the production feed would violate the written contract. S26 is the page that matches this bot |
| Quote at `processed` | S7 and the RPC Fast arb digest | A one-pool update can be rolled back while the other leg is still in the quote. Confirmed + fail-closed stays |
| Stake share 78% / 92–93% / 95%+ | `solana-mev`, Dysnix MEV/arb notes, `jito-explained-bundles-tips-mev-solana` | Any one of these as a capacity assumption is unjustified |
| Tip paid on revert vs tip dies with the bundle | `jito-explained-bundles-tips-mev-solana` vs `solana-mev` | Mis-accounting profit. Atomic reading stands until S15 is re-read |
| Beam 50 ms and Beam 330 ms, both vs ~457 ms, n=20 | `solana-transaction-landing-rate` and the Dysnix MEV note | Two samples, both below the author’s own n ≥ 1,000 rule. Do not encode either delay |
| Shred lead of 5 ms, 50–200 ms, hundreds of ms, or ~2 minutes | S6, S13, S18, S22, `integration-guide-jito-shreadstream-rust-typescript-go` | Different baselines mixed into one “how early shreds are” number |
| Aperture $499 vs pricing-page $629 vs product-page $699 | S7, S22, S24 vs S10, S12 | A blog price in config will be wrong on the day it is typed |
| TxStream plan name Velocity vs Stream | S26 vs S27 vs S28 vs S22 | Same product, four labels. Read the dashboard |
| “Only the compute fee is lost” on a reverted arb | `solana-mev` and the RPC Fast arb digest | Ignores base fee vs tip vs priority fee, and ignores the conflicting tip sentence. Account fees from the sealed transaction, not from the slogan |
| Public RPC “100 requests / 10 seconds” | Free-endpoint article S14; our search did not return that cluster page | Do not size retries from it |
| Alpenglow “150 ms finality already in force” | S22, explainer URL still unread | Do not change the ~400 ms slot heartbeat |
| 2023 MEV roadmap still describes an Ethereum-style mempool | `dysnix-roadmap-mev-projects` | Not a Solana design. Solana has no global public mempool of the pre-PBS kind |
| SIMD-286 cited for a 100M CU claim | `how-to-land-transactions-solana` | The linked GitHub path is about CPI nesting. The citation does not support that CU number |
| `docs/02-workspace-and-crate-ownership.md` names `arb-quote`, `arb-routing`, `arb-optimizer`, `arb-flashloan-kamino`, `arb-simulation`, `arb-risk` | Those paths are not `[workspace].members` in `Cargo.toml` (read 2026-12-08) | Implementers following the old doc will look for crates that are not in the build. Use the member list in the playbook |

Sandwiching is described on the MEV pages as an attack. This workspace is atomic two-pool arbitrage with a flash loan. Sandwich logic stays out.

## 6. What applies today, and what is future only

**Applies today (already true; this research does not ask for a patch):**

- WebSocket confirmed ingestion, HTTP snapshots after a gap, one snapshot provider.
- Local integer quotes in the DEX adapters. DLMM math in [`../protocols/meteora-dlmm/README.md`](../protocols/meteora-dlmm/README.md) and `docs/meteora/00-index.md`.
- Two-pool atomic cycle funded by `arb-kamino-klend`.
- Transaction v1 without ALTs.
- Jito bundle rules that match S15, including the 1,000-lamport floor and the “receipt is not profit” rule.
- Simulation before send. Risk gate and kill switch. Live submit remains off without an explicit human decision.
- Diagnosis order for drops: blockhash, then CU limit, then path, then fee. The 0.00002–0.00005 SOL “usually enough” band is not a constant (`why-do-solana-transactions-get-dropped`).

**Future options only (do not add because an article ranked them):**

- Yellowstone gRPC, ShredStream, TxStream, Beam, bloXroute, DoubleZero, Helius Sender, Astralane, Lil-JIT.
- `processed` quotes, three-hop routes, Jupiter sidecar, PumpSwap or launch-sniper venues.
- Address lookup tables (would be a new transaction version and an ADR).
- On-chain minimum-output assert.
- Multi-region Block Engine fan-out.
- Copying vendor p50/p95 targets into Prometheus alert thresholds. Add a metric from this process if it is missing. Do not copy their SLO.

**Explicitly rejected as production policy:** replacing WebSocket, quoting at `processed`, packing v1 transactions with ALTs, and treating ADR 0004 as “gRPC is already on.”

## 7. Where to read next

| Question | File |
| --- | --- |
| Step-by-step against crates | [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md) |
| Keep / future / rejected table | [RECOMMENDATIONS_FOR_SOLANA_HFT.md](RECOMMENDATIONS_FOR_SOLANA_HFT.md) |
| Runtime path | [SOLANA_HFT_ARCHITECTURE.md](SOLANA_HFT_ARCHITECTURE.md) |
| Arb commentary | [SOLANA_ARBITRAGE.md](SOLANA_ARBITRAGE.md) |
| MEV pipeline | [SOLANA_MEV.md](SOLANA_MEV.md) |
| Bundles and tips | [JITO_AND_EXECUTION.md](JITO_AND_EXECUTION.md), [TRANSACTION_LANDING.md](TRANSACTION_LANDING.md) |
| Feeds | [WEBSOCKET_AND_STREAMING.md](WEBSOCKET_AND_STREAMING.md), [YELLOWSTONE_GRPC.md](YELLOWSTONE_GRPC.md), [SHREDS_AND_LOW_LATENCY.md](SHREDS_AND_LOW_LATENCY.md) |
| Providers and price | [RPC_INFRASTRUCTURE.md](RPC_INFRASTRUCTURE.md), [RPC_PROVIDER_COMPARISON.md](RPC_PROVIDER_COMPARISON.md), [RPC_FAST_PRODUCT_ANALYSIS.md](RPC_FAST_PRODUCT_ANALYSIS.md), [FREE_INFRASTRUCTURE_OPTIONS.md](FREE_INFRASTRUCTURE_OPTIONS.md) |
| Numbers that must not be merged | [OUTDATED_AND_UNVERIFIED_CLAIMS.md](OUTDATED_AND_UNVERIFIED_CLAIMS.md) |
| DLMM formulas | [`../protocols/meteora-dlmm/README.md`](../protocols/meteora-dlmm/README.md) |

Per-article files (S18–S29), all retrieved 2026-12-08:

- [articles/jito-explained-bundles-tips-mev-solana.md](articles/jito-explained-bundles-tips-mev-solana.md)
- [articles/how-to-improve-your-jito-bundle-landing-rate-on-solana.md](articles/how-to-improve-your-jito-bundle-landing-rate-on-solana.md)
- [articles/integration-guide-jito-shreadstream-rust-typescript-go.md](articles/integration-guide-jito-shreadstream-rust-typescript-go.md)
- [articles/how-to-land-transactions-solana.md](articles/how-to-land-transactions-solana.md)
- [articles/solana-transaction-landing-rate.md](articles/solana-transaction-landing-rate.md)
- [articles/why-do-solana-transactions-get-dropped.md](articles/why-do-solana-transactions-get-dropped.md)
- [articles/solana-transaction-fees-explained.md](articles/solana-transaction-fees-explained.md)
- [articles/solana-websocket-subscriptions.md](articles/solana-websocket-subscriptions.md)
- [articles/solana-swqos-staked-connections.md](articles/solana-swqos-staked-connections.md)
- [articles/solana-mev.md](articles/solana-mev.md)
- [articles/solana-node-providers.md](articles/solana-node-providers.md)
- [articles/dysnix-roadmap-mev-projects.md](articles/dysnix-roadmap-mev-projects.md)

Digest scratches with **no** article file yet: `solana-liquidation-bot-guide`, `low-latency-solana-playbook-hft-traders`, `solana-trading-bot-guide`, `how-solana-ai-agents-capture-arbitrage-opportunities`, `solana-arbitrage-bot-setup` (RPC Fast host; the Dysnix URL is S7 and lives in the arb topic note), `solana-same-block-execution-rpc-fast`, `track-solana-dex-pools-real-time-guide`, `solana-rpc-for-arbitrage`.

Earlier full reads that still have no `articles/<slug>.md` (content is in the topic notes): HFT strategy S5, Dysnix MEV S6 (and the duplicate `solana-rpc-for-mev` URL), Dysnix arbitrage setup S7, Mizar S8, provider comparison skim S9, `shredstream-vs-geyser` S13, free-endpoint skim S14.
