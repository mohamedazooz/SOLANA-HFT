# ARCHITECTURE — C4 Model (Mermaid)

> **Status:** System/context specification (C4). The `hft-*` containers are a **proposal**, not workspace members. Implemented boundaries: [`architecture/SYSTEM_OVERVIEW.md`](architecture/SYSTEM_OVERVIEW.md) and [`architecture/CRATE_AND_MODULE_LAYOUT.md`](architecture/CRATE_AND_MODULE_LAYOUT.md). Code-mapped hot path: [`audit/RUNTIME_ARCHITECTURE.md`](audit/RUNTIME_ARCHITECTURE.md). Doc index: [`DOCUMENTATION.md`](DOCUMENTATION.md).
>
> Diagrams are Mermaid.js. "Current" = today's `arb-*` crates; "Target" = the unadopted `hft-*` sketch in `docs/DECISIONS.md` ADR-0003 (a different series from `docs/adr/0003-institutional-architecture.md`, which keeps `arb-*` names). Yellowstone on the context diagram is optional code, not the production account path. Address lookup tables are not part of Transaction v1.

---

## Level 1 — System Context

```mermaid
C4Context
  title System Context — SOLANA-HFT Arbitrage Engine

  Person(finOfficer, "Financial Officer", "Approves capital, daily-loss, go/no-go")
  Person(operator, "Operator / SRE", "Runs modes, kill switch, watches metrics")

  System(hft, "SOLANA-HFT Engine", "Atomic 2-pool arbitrage, flash-loan funded, Transaction v1")

  System_Ext(solanaRpc, "Solana JSON-RPC (HTTP)", "Primary + fallbacks (Alchemy/Helius/Shyft/OnFinality)")
  System_Ext(solanaWs, "Solana WebSocket PubSub", "Account/slot/program-log streams")
  System_Ext(yellowstone, "Yellowstone / Geyser gRPC", "Optional low-latency account stream + write-version")
  System_Ext(jito, "Jito Block Engine + BAM DBI", "Bundle submission, tip accounts, MEV protection")
  System_Ext(meteora, "Meteora (DLMM + DAMM v2)", "Pools, bin arrays, curves")
  System_Ext(raydium, "Raydium (CPMM + CLMM)", "Pools, tick bitmaps")
  System_Ext(kamino, "Kamino kLend", "Flash borrow / repay, origination fee")
  System_Ext(prom, "Prometheus", "Metrics scrape")

  Rel(finOfficer, hft, "Approves / reviews evidence")
  Rel(operator, hft, "Operates, halts")
  Rel(hft, solanaRpc, "RPC: blockhash, sim, send, getTransaction")
  Rel(hft, solanaWs, "Subscribe account/slot/logs")
  Rel(hft, yellowstone, "Geyser account stream (optional)")
  Rel(hft, jito, "Send bundles, fetch tips/status")
  Rel(hft, meteora, "Decode/quotes/instructions")
  Rel(hft, raydium, "Decode/quotes/instructions")
  Rel(hft, kamino, "Flash borrow/repay")
  Rel(hft, prom, "Expose /metrics")
```

---

## Level 2 — Containers (Target)

```mermaid
C4Container
  title Containers — Target hft-* layout

  Person(op, "Operator / SRE")

  System_Boundary(engine, "SOLANA-HFT Engine") {
    Container(hftd, "apps/hftd", "Single binary: run/shadow/replay/reconcile/scan", "Rust")
    Container(market, "hft-market", "Ingest + normalize + account store + snapshot", "Rust")
    Container(protocols, "hft-protocols", "DEX/flash-loan adapters (no I/O)", "Rust")
    Container(costs, "hft-costs", "Single cost model, oracle, fees, rent", "Rust")
    Container(strategy, "hft-strategy", "Candidate gen, sizing, EV", "Rust")
    Container(risk, "hft-risk", "Limits, exposure, kill switch", "Rust")
    Container(tx, "hft-tx", "Tx build, CU tuning, ALT, v1 seal", "Rust")
    Container(submit, "hft-submit", "Jito/SWQoS/RPC, retry, idempotency", "Rust")
    Container(settle, "hft-settle", "Finalized settlement, double-entry ledger", "Rust")
    Container(rpc, "hft-rpc", "One RPC client: failover, metrics, rate limit", "Rust")
    Container(obs, "hft-obs", "Metrics, tracing, alerts", "Rust")
    Container(signer, "hft-signer", "Signing w/ allowlist; key in KMS/HSM", "Rust (separate process)")
    ContainerDb(journal, "Submission Journal (WAL)", "Pre-send durable record", "JSON/append-log")
    ContainerDb(ledger, "Double-Entry Ledger", "Chain-bound, immutable history", "JSON/append-log")
  }

  System_Ext(rpcExt, "Solana RPC/WS/Geyser")
  System_Ext(jitoExt, "Jito")
  System_Ext(dexExt, "Meteora / Raydium / Kamino")
  System_Ext(kms, "KMS / Secret Manager")
  System_Ext(promExt, "Prometheus")

  Rel(op, hftd, "Runs / halts")
  Rel(hftd, market, "Drive cycles")
  Rel(market, rpcExt, "WS/Geyser ingest; HTTP recovery")
  Rel(hftd, strategy, "Evaluate candidates")
  Rel(strategy, protocols, "Quote pools")
  Rel(strategy, costs, "Cost/valuation")
  Rel(strategy, risk, "Admission check")
  Rel(hftd, tx, "Compose/seal")
  Rel(tx, submit, "Dispatch")
  Rel(submit, jitoExt, "Bundles/tips")
  Rel(submit, rpc, "Send via RPC")
  Rel(rpc, rpcExt, "Unified RPC")
  Rel(submit, journal, "Write pre-send")
  Rel(hftd, settle, "Finalize")
  Rel(settle, rpcExt, "getTransaction")
  Rel(settle, ledger, "Append entries")
  Rel(signer, kms, "Fetch key")
  Rel(tx, signer, "Request signature")
  Rel(obs, promExt, "Metrics")
```

---

## Level 3 — Components (key containers)

### 3.1 hft-market (ingest → snapshot)

```mermaid
C4Component
  title Components — hft-market
  Container_Boundary(m, "hft-market") {
    Component(ws, "WebSocket Provider", "SolanaWebSocketProvider", "Rust")
    Component(grpc, "Geyser Normalizer", "yellowstone.rs", "Rust")
    Component(feed, "Feed Drainer", "Account/Slot/Connected events", "Rust")
    Component(store, "Account Store", "ordered apply, head/fork/uncertainty", "Rust")
    Component(snap, "Snapshot Builder", "coherent bundle, skew/staleness", "Rust")
  }
  Rel(ws, feed, "FeedEvent")
  Rel(grpc, feed, "FeedEvent")
  Rel(feed, store, "apply")
  Rel(store, snap, "bundle()")
```

### 3.2 Decision path (strategy + costs + risk)

```mermaid
C4Component
  title Components — decision path
  Container_Boundary(d, "hft-strategy / hft-costs / hft-risk") {
    Component(eval, "Loop Evaluator", "evaluate_loop", "Rust")
    Component(router, "MultiDex Router", "owner-based dispatch", "Rust")
    Component(opt, "Sizing Optimizer", "optimal q", "Rust")
    Component(cost, "Cost Model", "fees+tip+oracle+rent", "Rust")
    Component(gate, "Risk Gate", "limits, exposure, kill switch", "Rust")
  }
  Rel(eval, router, "quotes")
  Rel(eval, opt, "size")
  Rel(opt, cost, "C(q)")
  Rel(eval, gate, "admit?")
```

### 3.3 Execution → settle

```mermaid
C4Component
  title Components — execution & settlement
  Container_Boundary(e, "hft-tx / hft-submit / hft-settle") {
    Component(compose, "Tx Composer", "tip→borrow→A→B→repay", "Rust")
    Component(seal, "V1 Sealer", "4096B / 64 addr / sign", "Rust")
    Component(dispatch, "Submitter", "Jito Block Engine/BAM + RPC", "Rust")
    Component(journal, "Journal (WAL)", "pre-send durable", "Rust")
    Component(track, "Tracker", "bundle/signature status", "Rust")
    Component(settle, "Settlement", "finalized reconcile", "Rust")
    Component(ledger, "Double-Entry Ledger", "immutable", "Rust")
  }
  Rel(compose, seal, "tx")
  Rel(seal, journal, "persist sig")
  Rel(journal, dispatch, "dispatch")
  Rel(dispatch, track, "status")
  Rel(track, settle, "finalized")
  Rel(settle, ledger, "entries")
```

#### Settlement semantics (implemented, edge-tested)

- **Double-entry zero-sum:** every finalized tx produces `DoubleEntryLine` postings (`arb-strategy::costs::build_double_entry_journal`) that sum to zero in each unit (`Lamports`, `LoanTokenRaw`); a residual ≠ 0 engages the kill switch.
- **Failed tx = fees only:** no loan-token delta, no flash fee, no ATA rent; realized PnL equals exactly `-(base_fee + priority_fee + tip)` (multi-signature base fee = `signers × lamports_per_signature`, precompile signatures billed the same way via `arb-tx::estimate_signature_fee`).
- **Zero tip:** with `tip = 0` no `expense:jito_tip` posting is emitted and the identity still holds.
- **New/closed ATA:** rent delta posts to `asset:ata_rent` (positive on creation, negative on refund).
- **Token-2022 transfer fee:** settlement uses ceiling division capped by `maximum_fee` (`token2022_transfer_fee_ceil`), matching the on-chain `get_transfer_fee` semantics the DLMM and Raydium adapters apply to their quotes.
- **Loan-fee parity:** the Kamino exact origination fee (round-half-away, minimum 1 unit) never under-counts the sizing estimate `amount × flash_loan_fee_sf / 2^60` by more than 1 unit (parity test in `crates/arb-kamino-klend/tests/fixtures.rs`).

---

## Current → Target delta (what changes)

- **New:** `hft-costs`, `hft-risk` (own crate), `hft-settle`, `hft-rpc`, `hft-signer` (process), `hft-obs`, `apps/hftd`.
- **Consolidated:** 7 simulators → 1; 3 RPC layers → `hft-rpc`; `main.rs`/scanner/examples → `apps/hftd`.
- **Preserved:** protocol math, integer-only decision math, zero-sum settlement identity, journal-before-send, kill switch, shadow/canary/live gating.

## Data flow (one line)
`Provider stream → normalize+dedupe(slot/write_version) → AccountStore → coherent Snapshot → adapters → quote → size → cost → risk → compose → seal → simulate → journal → submit → track → finalized settle → double-entry ledger → (residual≠0 ⇒ kill switch; estimate-vs-actual ⇒ cost feedback)`.