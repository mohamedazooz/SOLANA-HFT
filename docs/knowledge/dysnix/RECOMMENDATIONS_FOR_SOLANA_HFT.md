# Recommendations for SOLANA-HFT

**Tags:** `Solana HFT`, `WebSocket`, `Jito`, `Tx Landing`, `Yellowstone gRPC`, `ShredStream`

Status key: **approved** means “already matches this repo, keep it.” **future-only** means “do not add it to the production path.” **rejected** means “conflicts with a correctness decision.”

No paid RPC, Yellowstone, ShredStream, TxStream, or Beam client is approved. Production account ingestion stays WebSocket. The default bot build does not subscribe when `GRPC_ENDPOINT` is set. `cargo build -p bot --features geyser` can connect, and that path refuses `processed`.

## Documented experience

The retrieval’s engineering conclusions, including which vendor sentences conflict, are in [ENGINEERING_EXPERIENCE.md](ENGINEERING_EXPERIENCE.md). The same conclusions mapped onto the crates that exist in `Cargo.toml` are in [ARBITRAGE_PLAYBOOK.md](ARBITRAGE_PLAYBOOK.md). Both were written 2026-12-08 from the notes already in this folder (S5–S29). They do not add a dependency or change a threshold. The tables below remain the status record.

## Pool discovery

| | |
| --- | --- |
| Current | Indexer or program scan as a candidate list, then on-chain verification. Bounded working set. Not every bin array on the program |
| Dysnix | Server-side Geyser filters instead of wide `getProgramAccounts` |
| Verification | Geyser filters are a real feature. Their latency win is unverified |
| Benefit | Less discovery CU, less client-side discard |
| Cost | Paid stream, or a 1-hour trial. Free tier limits `getProgramAccounts` to 1 rps |
| Changes | None now |
| Compatibility | Discovery must remain outside protocol crates |
| Status | **future-only** for gRPC filters. **approved** to keep bounded HTTP discovery |

## WebSocket ingestion

| | |
| --- | --- |
| Current | Confirmed `accountSubscribe` + `slotSubscribe`, sharded sockets, fail closed, HTTP snapshot after any gap |
| Dysnix | WebSocket is a fallback; expect 150–300 ms; use shreds or Geyser as primary |
| Verification | Best-effort PubSub is true (no replay cursor in this repo’s docs). The millisecond gap is unverified |
| Benefit of keeping WS | Matches the written production contract and the unlinked gRPC worker |
| Cost | Provider subscription quotas. RPC Fast free tier allows 3 subscriptions, which is too small |
| Changes | None |
| Compatibility | Required by the task constraint and by `docs/03-live-data-and-websocket.md` |
| Status | **approved** (keep). Dysnix’s “replace WebSocket” advice is **rejected** for production |

## State sync and write version

| | |
| --- | --- |
| Current | Local sequence for WebSocket and HTTP. Chain `write_version` only if a Yellowstone notice is normalized. ADR 0004 describes cross-source merge. The subscriber is not linked |
| Dysnix | `from_slot` replay on Yellowstone |
| Verification | `from_slot` is widely documented and was not re-read upstream this session |
| Benefit | Fewer full snapshots after a blip, if a stream exists |
| Cost | A linked client plus a provider that honors `from_slot` |
| Changes | None until a human approves a second feed |
| Compatibility | Must not compare local sequence numbers with chain write versions |
| Status | **future-only** |

## Snapshots

| | |
| --- | --- |
| Current | Confirmed `getMultipleAccounts` for bootstrap, recovery, and new keys. One provider per snapshot. Do not mix accounts from two RPCs |
| Dysnix | Still use HTTP for details and backfill beside a fast stream |
| Verification | Matches both the vendor’s “combination D” and this repo |
| Benefit | Coherent multi-account views |
| Cost | CU on the read URL |
| Changes | None |
| Status | **approved** |

## Quote engine and DLMM simulation

| | |
| --- | --- |
| Current | Adapter-owned integer math. Quote engine must not reimplement DEX formulas. Meteora specifics live in `arb-meteora-dlmm` and `docs/meteora/` |
| Dysnix | Path search under 20 ms; Jupiter sidecar; cover Orca, Phoenix, PumpSwap |
| Verification | The 20 ms budget is a slogan. Jupiter is an external dependency this repo does not use |
| Benefit of a sidecar | Less venue code. Cost is a new trust boundary and a new failure mode |
| Changes | None |
| Status | **rejected** as a required change. DLMM math stays in the Meteora docs, not in this tree |

## Arbitrage routes

| | |
| --- | --- |
| Current | Two-pool atomic cycle, flash-loan funded |
| Dysnix | 2- and 3-hop, long-tail pools, `processed` commitment |
| Verification | `processed` can be reorged. This strategy quotes several accounts together |
| Status | `processed` quotes stay **rejected**. Routes of 3 to 6 hops are evaluated because the operator enabled them on 2026-12-09; two-pool loops stay. Long-tail venue expansion is **future-only** |

## Flash loans

| | |
| --- | --- |
| Current | Kamino borrow and repay in `arb-kamino-klend`, one transaction with the swaps |
| Dysnix | Not a Kamino design. The arbitrage article only says the route should be atomic |
| Status | **approved** to keep Kamino as the loan adapter. No Dysnix change |

## Transaction construction and compute budget

| | |
| --- | --- |
| Current | Transaction v1, 4,096-byte cap, no address lookup tables. Compute limit from simulation, priority fee from `getRecentPrioritizationFees`, capped |
| Dysnix | Use ALTs. Do not request the default 1.4M CU. Priority fee = limit × price |
| Verification | Fee formula matches the design already in the README. ALTs contradict v1 in `arb-tx` |
| Status | Compute sizing **approved** (already). ALTs **rejected** for v1. A v0+ALT path would be a new transaction version and is **future-only** only if an ADR says so |

## Jito execution

| | |
| --- | --- |
| Current | Bundles of 1..=5, minimum non-zero tip 1,000 lamports, Block Engine vs DBI by wire size, journal before send |
| Dysnix | Same Jito rules, plus multi-region fan-out, dynamic tips at 50–70% of profit, Astralane and Lil-JIT |
| Verification | 5 transactions and 1,000 lamports match https://docs.jito.wtf/lowlatencytxnsend/ (2026-12-08). Profit-share percentages do not |
| Benefit | Protocol path is already integrated |
| Cost | SOL tips and base fees when live. No SaaS fee for Jito’s default 1 rps |
| Changes | None required by this research |
| Status | Jito dispatcher **approved**. Extra relays and fan-out **future-only** |

## Transaction landing

| | |
| --- | --- |
| Current | Bundle id is not profit. Finalized deltas are. Landing EWMA orders size; the risk gate admits |
| Dysnix | 99% landing SLO, Beam for lower delay, parallel send |
| Verification | Their Beam test landed 100% of 20 transactions and only compared delay |
| Status | Measurement policy **approved**. Beam and parallel send **future-only**. Do not encode their SLO |

## Profit and risk

| | |
| --- | --- |
| Current | Risk gate, kill switch, daily loss, realized ledger. Live submit off by default |
| Dysnix | Simulate first. On-chain assert that output covers the minimum |
| Verification | Simulation is already required. An on-chain assert needs program work and an ADR |
| Status | Simulation **approved**. On-chain assert **future-only** |

## Monitoring

| | |
| --- | --- |
| Current | Optional Prometheus: cycles, opportunities, simulations, submits, landings, risk rejections, slot uncertainty, fee, profit |
| Dysnix | p50/p95/p99, slot lag ≤ 2, per-relay accept rate, failover in seconds |
| Verification | The metrics are good practice. Their numeric targets are not measured here |
| Changes | None in this pass. If a metric is missing, add it from **this** process, not from a blog target |
| Status | Direction **approved**. Thresholds copied from Dysnix **rejected** |

## Article batch retrieved 2026-12-08

These rows add what the new [articles/](articles/) files change. They do not reopen items already marked above.

| Topic | What the new pages say | Status here |
| --- | --- | --- |
| WebSocket scope | [solana-websocket-subscriptions.md](articles/solana-websocket-subscriptions.md) keeps PubSub for a narrow account set and only moves to gRPC for chain-wide or ~50-program feeds. It also says assume gaps, restore subscriptions, and backfill with HTTP | **Approved** as a description of the current path. The printed 100–300 ms vs &lt;50 ms table stays unverified. “Guaranteed” gRPC delivery is **rejected** as a claim |
| Landing measurement | Count at confirmed, parallel paths, n ≥ 1,000, failures stay in the denominator ([solana-transaction-landing-rate.md](articles/solana-transaction-landing-rate.md)) | **Approved** as a research rule. No harness was added. Their Beam table (n=20, 100% success, 50 ms vs 457 ms) is **rejected** as evidence |
| Drop order | Check blockhash, then CU limit, then path, then fee ([why-do-solana-transactions-get-dropped.md](articles/why-do-solana-transactions-get-dropped.md)) | **Approved** as diagnosis order. The 0.00002–0.00005 SOL “usually enough” band is **rejected** as a constant |
| Fee formula | `ceil(price × limit / 1_000_000)` on the requested CU limit, local to writable accounts | **Approved**. Already how this repo describes priority fees. Percentile tables and a 10% CU margin are **rejected** as hardcoded policy |
| SWQoS vs fee vs bundle | Three different failures ([solana-swqos-staked-connections.md](articles/solana-swqos-staked-connections.md)) | Vocabulary **approved**. Turning on SWQoS or Beam is **future-only** |
| ShredStream SDKs | Rust, TypeScript, and Go clients named in the integration guide, plus a “~2 minutes earlier than Yellowstone” line | SDKs **rejected** as dependencies. The two-minute figure is **rejected** as an unverified outlier next to the millisecond claims on sibling pages |
| Jito stake | 78%, 92–93%, and 95%+ appear in vendor text | **Rejected** as an input. See the claims file |

## Explicit non-recommendations

- Do not add `yellowstone-grpc`, ShredStream, TxStream, Beam, bloXroute, DoubleZero, or Helius Sender as Cargo dependencies because a comparison table ranked them.
- Do not set `ENABLE_LIVE_SUBMIT`.
- Do not put RPC URLs, tokens, or tip accounts in the repo.
- Do not switch quote commitment to `processed`.
- Do not treat ADR 0004 as “gRPC is already production.” The worker is a stub.
