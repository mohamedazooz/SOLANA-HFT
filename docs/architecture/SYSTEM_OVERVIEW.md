# System overview — off-chain bot and on-chain programs

**Status date:** 2026-12-08. This page describes the workspace that `Cargo.toml` actually builds. It does not approve live submission, a paid stream, or a new on-chain program.

**Arabic.** المحرّك بوت Rust خارج السلسلة. الذرّية تأتي من معاملة Solana واحدة (أو حزمة Jito) تستدعي برامج Meteora وRaydium وKamino وSPL الموجودة. لا يوجد برنامج مراجحة خاص في هذا المستودع. مسار الحسابات الإنتاجي هو WebSocket. محاكاة المعاملة ليست هبوطاً، ومعرّف الحزمة ليس ربحاً.

Label key used on every architecture page: **implemented** (in this tree today), **recommended** (keep or tighten without a rewrite), **future** (needs an explicit human gate before any dependency, endpoint, or submit change), **rejected** (conflicts with a correctness rule already written).

## What this system is

SOLANA-HFT is an off-chain atomic two-pool arbitrage engine. One cycle is: borrow token A from Kamino, swap A→B, swap B→A, repay A, inside one Solana Transaction v1 (documented cap 4,096 bytes, no address lookup tables). The binary is `apps/bot` (`bot`, plus `scan_multi` and `generate_loops`).

There is no `programs/` tree and no custom arbitrage program. On-chain behavior is whatever the existing venue programs enforce when the bot’s instructions run.

## End-to-end loop

```mermaid
flowchart TB
  subgraph offchain [OffChainBot]
    disc[DiscoveryBoundedScan]
    ws[WebSocketIngestConfirmed]
    http[HttpSnapshotRecovery]
    store[AccountStoreSnapshot]
    quote[AdapterQuotesInteger]
    route[StrategyTwoPoolCycle]
    tx[SealTransactionV1]
    sim[SimulateSealedTx]
    risk[RiskGateKillSwitch]
    journal[JournalBeforeSend]
    jito[JitoBundleDispatcher]
  end

  subgraph chain [OnChainExistingPrograms]
    kamino[KaminoKlend]
    dlmm[MeteoraLbClmm]
    ray[RaydiumCpmmClmm]
    damm[MeteoraDammV2]
    spl[SplTokenAndToken2022]
  end

  subgraph humans [HumanGates]
    op[OperatorModeAndKillSwitch]
    approve[LiveSubmitApproval]
  end

  disc --> http
  ws --> store
  http --> store
  store --> quote
  quote --> route
  route --> tx
  tx --> sim
  sim --> risk
  risk --> journal
  journal --> jito
  op --> risk
  approve --> jito

  jito -->|"instructions only"| kamino
  jito --> dlmm
  jito --> ray
  jito --> damm
  kamino --> spl
  dlmm --> spl
  ray --> spl
  damm --> spl
```

Optional Yellowstone gRPC is drawn below as a second read leg. The default build does not open that socket. See [ONCHAIN_OFFCHAIN_BOUNDARIES.md](ONCHAIN_OFFCHAIN_BOUNDARIES.md).

```mermaid
flowchart LR
  subgraph reads [AccountReads]
    wsProd[WebSocketProduction]
    httpFix[HttpGetMultipleAccounts]
    grpcOpt[YellowstoneOptionalFeature]
  end
  store2[AccountStore]
  wsProd --> store2
  httpFix --> store2
  grpcOpt -.->|"only cargo feature geyser plus endpoint"| store2
```

## Data flow (one cycle)

| Step | Owner | Data | Status |
| --- | --- | --- | --- |
| Candidate pools | `apps/bot` scanner / inventory, then on-chain account checks | Bounded working set | **implemented** |
| Live accounts | `arb-ingestion` PubSub: `accountSubscribe`, `slotSubscribe`, `logsSubscribe`. Shards in `apps/bot/src/feed.rs`. Commitment for account subs is confirmed | Slot on the notice. Local arrival counter, not a Geyser `write_version` | **implemented** |
| Gap repair | `arb-provider` HTTP `getMultipleAccounts`. One provider per snapshot. Disconnect, overflow, or fork uncertainty stops quoting until replace | Full account bytes | **implemented** |
| Coherent view | `arb-state` `AccountStore` → `SnapshotView` | Owner, data, slot, provenance | **implemented** |
| Quote | `arb-meteora-dlmm`, `arb-raydium`, `arb-damm-v2` behind `arb-protocol-interface`. Kamino terms in `arb-kamino-klend` | Integer token units, fee breakdown, required accounts | **implemented** |
| Size and admit | `arb-strategy` (graph, optimizer, costs, risk) orchestrated by `arb-executor::loop_eval` | Net profit after costs. Landing EWMA orders size; the gate admits | **implemented** |
| Seal | `arb-tx` Transaction v1 | Instructions, CU budget, tip transfer, 4,096-byte check | **implemented** |
| Simulate | `arb-executor` `Simulator` via HTTP `simulateTransaction` on the sealed bytes | Units consumed, logs. Not a landing proof | **implemented** |
| Submit | `JitoBundleDispatcher` in `arb-executor` (`ureq`). Block Engine when each tx ≤ 1,232 bytes; configured DBI when a v1 tx is larger | Bundle of 1..=5. Non-zero tip below 1,000 lamports rejected | **implemented** |
| Realize | Journal, then `getSignatureStatuses` / `getBundleStatuses`, then finalized deltas | `bundle_id` is a receipt. Profit is finalized token and SOL deltas | **implemented** |

HTTP is bootstrap, recovery, blockhash, simulation, fee samples, and submit. It is not the account hot path. **implemented**.

## Trust boundaries

| Boundary | Who is trusted for what | What is not trusted |
| --- | --- | --- |
| RPC and WebSocket providers | Delivery of bytes and a slot context | Economic truth, completeness, or that a gap did not drop an update. PubSub here has no replay cursor |
| Account bytes | Nothing until owner, discriminator, layout, and PDA checks in the adapter pass | A quote built on missing or unknown fee inputs. Those reject |
| Off-chain quote | A candidate size and a min-out for the instruction | Profit. The venue program and the token program settle the swap |
| `simulateTransaction` | A preflight of the sealed transaction against the node’s view | Inclusion, bundle auction outcome, or finalized PnL |
| Jito Block Engine | Receipt of a bundle (`bundle_id`) and later bundle status | Realized profit. A `received` status is not a fill |
| Signer and `ENABLE_LIVE_SUBMIT` | Default mode is Production with live submit enabled (operator approval 2026-12-09). The signer backend stays Disabled, so there is still no key in the repo and no signed wire until the operator sets one. Shadow profile and `ENABLE_LIVE_SUBMIT=false` do not submit | A vendor article or an ADR that was not this approval |
| Custom on-chain program | Not in this trust model. There is no program account this repo deploys | A future program would be a new trust root (upgrade authority, CU, account metas). It is not assumed |

Confirmed commitment is a correctness choice for a two-pool quote: a `processed` notice can move one pool and roll back. **rejected** for the quote path. Official commitment language: `processed` is the node’s newest view and can roll back; `confirmed` is a supermajority vote; `finalized` is for irreversible off-chain settlement ([Solana commitment guide](https://solana.com/developers/migrate-to-solana/complete-guide), retrieved via Solana MCP 2026-12-08).

## What “on-chain” means here

On-chain means the programs the transaction calls:

| Venue | Crate | Role |
| --- | --- | --- |
| Meteora DLMM `lb_clmm` | `arb-meteora-dlmm` | Bin ladder quote and swap instructions. Pinned `commons` rev `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1`. Not DLMM Pro |
| Raydium CPMM / CLMM | `arb-raydium` | Second-leg or same-venue pool math and instructions |
| Meteora DAMM v2 | `arb-damm-v2` | Different program from DLMM. Separate math |
| Kamino kLend | `arb-kamino-klend` | Flash borrow and repay only |
| SPL Token / Token-2022 | adapters via `arb-protocol-interface` | Transfer and extension checks. Unknown extensions reject |

Solana’s own DeFi description matches this shape: programs in one transaction call each other with CPI, and a failure reverts the whole transaction ([Build DeFi on Solana](https://solana.com/developers/defi), Solana MCP 2026-12-08). That page also states a 4,096-byte maximum for a v1 transaction. The dollar-volume and CU figures on the same marketing page are not parameters for this bot.

## What stays off the chain

Discovery, integer quotes, route search, sizing, risk, simulation, journaling, and Jito submission are off-chain. Detail and the “when a custom program would matter” test are in [ONCHAIN_OFFCHAIN_BOUNDARIES.md](ONCHAIN_OFFCHAIN_BOUNDARIES.md).

## Related maps

| Question | Document |
| --- | --- |
| Crate boundaries and layering agents | [CRATE_AND_MODULE_LAYOUT.md](CRATE_AND_MODULE_LAYOUT.md) |
| What may change later | [RECOMMENDED_EVOLUTION.md](RECOMMENDED_EVOLUTION.md) |
| Code-mapped hot path | [`../audit/RUNTIME_ARCHITECTURE.md`](../audit/RUNTIME_ARCHITECTURE.md) |
| C4 proposal (`hft-*` names) | [`../ARCHITECTURE.md`](../ARCHITECTURE.md) — proposal, not the member list |
| Dysnix mapping | [`../knowledge/dysnix/SOLANA_HFT_ARCHITECTURE.md`](../knowledge/dysnix/SOLANA_HFT_ARCHITECTURE.md) |
| Merge policy if a second feed exists | [`../adr/0004-multi-source-write-version-and-feed-merge.md`](../adr/0004-multi-source-write-version-and-feed-merge.md) |

## Sources used for this page

- Workspace `Cargo.toml` members and `apps/bot/src/yellowstone_grpc.rs` / `geyser_impl.rs`, read 2026-12-08.
- [Solana: Build DeFi](https://solana.com/developers/defi) — atomic CPI, v1 size. Marketing totals on that page are unused.
- [Solana: commitment levels](https://solana.com/developers/migrate-to-solana/complete-guide).
- [`simulateTransaction`](https://solana.com/docs/rpc/http/simulatetransaction) as linked from the Kit type docs returned by Solana MCP.
- Jito send rules already checked in this repo against [Jito low-latency send](https://docs.jito.wtf/lowlatencytxnsend/) (source S15 in the Dysnix registry). This page does not re-litigate tip accounts or stake share.
- Dysnix / RPC Fast notes are vendor claims. They are cited from [`../knowledge/dysnix/README.md`](../knowledge/dysnix/README.md), not treated as measurements.
