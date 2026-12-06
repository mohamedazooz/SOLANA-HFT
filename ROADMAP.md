# SOLANA-HFT Engineering Roadmap

## Phase 1 — Core Protocol & Snapshot Correctness (Completed on `feat/dlmm-multipool-flashloan-execution`)
- Enforce Anchor discriminators, ownership, PDA verification, and reserve/oracle checks across `arb-meteora-dlmm`.
- Fail-closed Token-2022 extension whitelist and TLV parsing (`TransferHook`, `Pausable`, `NonTransferable`, `PermanentDelegate`, frozen accounts rejected).
- Explicit `MissingAccount` detection for `BinArrayBitmapExtension` and adaptive `BinArray` traversal with gap-jumping depth boundaries.
- Coordinated `AccountStore` locking, monotonic `FeedEvent::Slot` updates, and `KillSwitch` escalation on repeated finalized state divergence.
- Elimination of `f32`/`f64` from Raydium CLMM quote impact metrics (`arb-raydium`).

## Phase 2 — Multi-Pool Graph, Sizing & Risk Accounting (Completed on `feat/dlmm-multipool-flashloan-execution`)
- Directed token/pool multigraph (`RouteGraph`) supporting 2-pool and multi-hop (`2..=6` pools) arbitrage discovery, sequential exact quoting, and composite ranking.
- Zero-fee Kamino flash reserve sizing compatibility and `SizingReport::{min_profitable_input, max_safe_input}` bounds.
- Atomic `PoolExposureLedger::release()` lifecycle cleanup on settled/failed transactions.
- Conservative fee-ledger `.sum()` enforcement and accurate fee-deviation reconciliation (`base + priority + tip`).

## Phase 3 — Solana Transaction V1, V0+ALT & Jito Bundles (Completed on `feat/dlmm-multipool-flashloan-execution`)
- Canonical `SealedV1::from_wire` wire deserialization, length/signature validation, and Ed25519 verification roundtrip.
- Multi-hop flash-loan transaction composer (`compose_multi_hop_flash_arb`).
- Solana `V0` + `AddressLookupTableAccount` builder, `Legacy` compiler, and `seal_auto` size/account-count selector (`V1 <= 64 keys`, `V0+ALT > 64 keys`).
- Multi-transaction (`1..=5` tx) Jito bundle dispatcher and `getTipAccounts` / `getBundleStatuses` / `getInflightBundleStatuses` client support.
- V0 `meta.loadedAddresses` support in finalized transaction reconciliation.

## Phase 4 — CI/CD Hardening & Reproducible Benchmarks (Completed on `feat/dlmm-multipool-flashloan-execution`)
- Dedicated GitHub Actions workflows for full workspace CI, DLMM quotes, arbitrage economics, transaction compatibility, supply-chain security (`cargo-audit`, `cargo-deny`, `gitleaks`), PR documentation/hygiene gate, and Devnet smoke checks.
- Reproducible release pipeline benchmark (`apps/bot/examples/bench_pipeline.rs`).

## Phase 5 — Operational Enhancements (Next Iterations)
- **Bot Live Multi-Hop Orchestration:** Wire `RouteGraph::discover_cycles` and `compose_multi_hop_flash_arb` directly into `apps/bot/src/cycle.rs` and `scanner/scan_multi` beyond standalone library crates (`arb-strategy`, `arb-tx`), gated behind per-route ALT provisioning for `> 64`-account cycles.
- **Address Lookup Table (ALT) Lifecycle Daemon:** Automated ALT creation/extension/warm-up tooling on Devnet and Mainnet-beta for large multi-hop routes requiring `V0+ALT` compression inside `1,232` bytes.
- **Provider Failover Counter Telemetry:** Wire `PooledRpcTransport` failover counts into `provider_failovers_total` Prometheus metrics in `apps/bot/src/cycle.rs`.
- **Upgrading Solana SDK Floor:** Migrate pinned 2.1 SDK crates when `dlmm-sdk` (`commons`) and `klend-interface` publish 3.x/4.x compatible releases to eliminate transitive `RUSTSEC` ignores in `deny.toml`.
