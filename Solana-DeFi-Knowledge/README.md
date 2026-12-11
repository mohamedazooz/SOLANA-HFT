# Solana DeFi Knowledge Base

**Purpose:** source-backed engineering reference for Kamino KLend and Meteora liquidity protocols, with a separate flash-loan arbitrage/HFT synthesis layer.

## Current capture status
- Latest mapped inventory: Kamino Build 334 URLs; Meteora Developer Guides 134 URLs; Meteora Core Products 85 URLs. These root counts may overlap and are not a unique URL count.
- Confirmed official documentation captures: **46 pages (11 Kamino, 35 Meteora)**. Three invalid Kamino route attempts were replaced with canonical source pointers and are not counted as official page captures.
- Source captures include DLMM Pro program and access-registry IDLs, Kamino KLend and KVault IDLs, Rust source, SDK manifests, lockfiles and exact Git commit pins.
- The mirror remains **partial**. See [coverage ledger](00-INDEX/COVERAGE.md).

## Navigation
- [Knowledge index](KNOWLEDGE_INDEX.md)
- [Coverage ledger](00-INDEX/COVERAGE.md)
- [Agent operating rules](AGENTS.md)
- [Kamino](01-KAMINO/)
- [Meteora](02-METEORA/)
- [Arbitrage and HFT](03-ARBITRAGE-HFT/)
- [Official references, source, manifests and IDLs](04-REFERENCES/)
- [Agent knowledge](05-AGENT-KNOWLEDGE/)

## Engineering synthesis and test results
- [Protocol quote math](03-ARBITRAGE-HFT/PROTOCOL-QUOTE-MATH.md)
- [Atomic arbitrage and fee ledger](03-ARBITRAGE-HFT/ATOMIC-ARBITRAGE-AND-FEE-LEDGER.md)
- [SOLANA-HFT integration blueprint](03-ARBITRAGE-HFT/SOLANA-HFT-INTEGRATION.md)
- [DLMM Pro accounts/IDL/Rust CPI](03-ARBITRAGE-HFT/DLMM-PRO-ACCOUNT-INSTRUCTION-IDL.md)
- [DLMM Pro exact swap ABI](03-ARBITRAGE-HFT/DLMM-PRO-SWAP-INSTRUCTION-CONTRACT.md)
- [Kamino flash-loan exact instruction contract](03-ARBITRAGE-HFT/KAMINO-FLASH-LOAN-INSTRUCTION-CONTRACT.md)
- [DAMM v1 legacy integration](02-METEORA/DAMM-V1-LEGACY-INTEGRATION.md)
- [Source/version/commit manifest](04-REFERENCES/SOURCE-VERSION-MANIFEST.md)
- [DLMM Pro Rust LiteSVM test results](03-ARBITRAGE-HFT/DLMM-PRO-RUST-TEST-RESULTS.md)
- [SDK local validation matrix](03-ARBITRAGE-HFT/DLMM-PRO-SDK-LOCAL-VALIDATION.md)
- [Devnet quote report](03-ARBITRAGE-HFT/DEVNET-DLMM-PRO-QUOTE-REPORT.md)
- [Devnet validation status](03-ARBITRAGE-HFT/DEVNET-VALIDATION-STATUS.md)

## Research discipline
1. Prefer official docs, then official SDK/program repositories, then independent research.
2. Preserve source URL, retrieval date, Git commit SHA, Git blob SHA and lockfile.
3. Distinguish official docs, source-verified facts, derived formulas, recommendations and version-sensitive claims.
4. Never treat a quote or simulation as proof of executable profitability.
5. Keep every fee component explicit and never subtract a fee twice.
6. Use one immutable, slot-consistent snapshot for every leg of a route.
7. Separate off-chain discovery/optimization from on-chain atomic execution.
8. Pin crate/npm versions, IDL bytes and program deployment versions separately.

## User project boundary
Primary integration target: `mohamedazooz/SOLANA-HFT`. Do not conflate it with the separate legacy repository `mohamedazooz/SOLANA_FLASHLOAN_ARBITUGE`. Preferred architecture is continuous Rust/WebSocket-driven scanning without gRPC.

## Devnet status
Read-only checks confirmed four program IDs and found 249 DLMM Pro pool accounts. A real Devnet quote succeeded. Live transaction simulation/execution remains pending because the public Devnet faucet returned HTTP 410; see the test status report.


## Latest protocol additions
- DAMM v1 now includes its canonical off-chain IDL (30 instructions, 5 accounts, 37 types, 66 errors) and a dedicated IDL/adapter contract. Do not confuse program IDL metadata 0.5.7 with the current TypeScript package 2.0.0.
- Kamino now includes the exact SDK package manifest and Yarn lockfile plus generated flash-borrow/flash-repay instruction builders and reserve-side flash-loan selection source.
- See [Kamino flash-loan SDK/program contract](01-KAMINO/KAMINO-FLASH-LOAN-SDK-AND-PROGRAM-CONTRACT.md) and [DAMM v1 IDL contract](02-METEORA/DAMM-V1-IDL-AND-ADAPTER-CONTRACT.md).


## Current SOLANA-HFT flash-loan audit (2026-12-11)

The current main repository already contains Kamino KLend flash-loan execution and a finalized Devnet Kamino → Meteora DLMM → Meteora DLMM → Kamino transaction proof. Read [the source-level integration audit](03-ARBITRAGE-HFT/SOLANA-HFT-FLASH-LOAN-INTEGRATION-AUDIT.md) before creating or changing crates. RPCFast's Quark index has an eligible DLMM LbPair mint-filter shape; see [RPCFast Solana HFT and Quark review](03-ARBITRAGE-HFT/RPCFAST-SOLANA-HFT-AND-QUARK.md).
