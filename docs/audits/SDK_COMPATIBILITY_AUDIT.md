# SDK and protocol integration audit

**Audit date:** 2026-12-21  
**Scope:** SDKs and protocol libraries currently used by `SOLANA-HFT`, quote/instruction boundaries, upstream version drift, and the safest upgrade path.  
**Rule:** A newer version is not an automatic upgrade. Runtime quote code must be pinned to a source revision, tested against official SDK/program behavior, and checked for Solana/Anchor/MSRV/license compatibility.

## Executive findings

1. **Raydium CLMM PDA validation was incomplete.** Current upstream `PoolState` contains `seed_index: [u8; 2]`; `create_customizable_pool_v2` includes its little-endian u16 seed in the PDA only when nonzero. The adapter previously derived every pool using legacy seeds, rejecting valid customizable-v2 pools. The adapter now decodes `seed_index`, derives both legacy and seeded PDAs correctly, and has a nonzero-seed regression test.
2. **Meteora Token-2022 test fixtures were internally inconsistent.** The official `LbPairExtension::get_token_programs` resolves programs from `token_mint_x_program_flag` and `token_mint_y_program_flag`. The fixture changed Mint/Vault account owners to Token-2022 but left the pool flag on classic SPL Token. The fixture now sets X's flag to enum value 1 as well as changing the account owners.
3. **Raydium SDK parity pin advanced** from `0.2.87-alpha` to current npm `0.2.88-alpha`. The package is pre-1.0 and GPL-3.0; it remains a CI-only oracle, not a runtime dependency. The new pin must pass the Devnet parity workflow before it is considered validated.
4. **Do not mass-upgrade Solana/Anchor.** The workspace deliberately keeps a Solana 2.x protocol/runtime line for current protocol SDKs and a narrowly scoped Solana 4.x transaction-v1 boundary in `arb-tx`. The latest Kamino/Meteora program workspaces have moved to Rust 1.89+/Solana 4.x/Anchor 1.2.x; that is not a drop-in replacement for the current workspace.

## Inventory and disposition

| Integration | Current implementation / pin | Upstream evidence | Decision |
|---|---|---|---|
| Solana RPC, account subscriptions, transaction v0 | Workspace Solana 2.x crates; lock resolves `solana-client 2.3.13`, `solana-sdk 2.3.1`, `solana-pubkey 2.4.0`, `solana-account-decoder-client-types 2.3.13` | Official Agave/Solana crates | Keep the v2 runtime boundary. Audit conversions at crate boundaries; do not mix Pubkey/Instruction types implicitly. |
| Solana transaction v1 | `solana-message 4.6.0`, `solana-transaction 4.3.0`, `solana-keypair 3.1.2`, `solana-instruction 3.5.1` aliases | Root workspace confines this to `arb-tx` and converts instructions at seal time | Keep isolated. Add no v4 types to protocol adapters or scanner state. |
| Anchor / SPL | `anchor-lang 0.31.3`, `anchor-spl 0.31.3`, `spl-token 7.0.0/8.0.0`, `spl-token-2022 6.0.0/8.0.1` coexist in lockfile | Current pinned Meteora/Kamino dependencies | Keep current pins. Explicitly choose the matching Token Program from on-chain pool flags and Mint account owner; never infer from a fixture or token symbol. |
| Meteora DLMM | Official Rust `commons 0.3.3`, pinned to `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1`; used for quote math, bin traversal and PDA helpers | Upstream `main` is now `commons 0.3.4`; official docs expose `quote_exact_in`, `get_bin_array_pubkeys_for_swap`, PDA and Token-2022 helpers | Keep the known commit for now; run 0.3.4 as a separate compatibility upgrade with quote parity and account-layout tests. Do not float the Git ref. |
| Meteora DAMM v2 | Local Rust adapter with ported pool decode, fee and swap math; no upstream Rust quote crate linked in this workspace | Official `damm-v2/rust-sdk` is the preferred Rust quote implementation; TypeScript `@meteora-ag/cp-amm-sdk 1.5.1` is MIT. Current upstream Rust workspace pins Rust 1.95, Agave 4.1.2 and Anchor 1.2.1 | Keep local adapter isolated for now. Add an official-SDK quote parity harness, but do not copy the upstream Rust workspace wholesale until its toolchain/types are reconciled. Use on-chain Pool state + Clock slot/timestamp, not API estimates. |
| Raydium CLMM | Local Rust adapter/quote math; official TypeScript SDK used as independent CI parity oracle. CI pin now `@raydium-io/raydium-sdk-v2 0.2.88-alpha` | npm latest is 0.2.88-alpha; official SDK is pre-1.0 and package license is GPL-3.0. Upstream PoolState source confirms optional `seed_index` in PDA seeds. | Keep exact version pin and CI-only use; no runtime bundling. Require Rust-vs-SDK quote, account-key, PDA and transaction-meta parity. Legal review before redistributing/bundling the GPL SDK. |
| Raydium CPMM | Local Rust port of official `raydium-cp-swap` state/fee/constant-product logic; no external runtime SDK | Official Raydium SDK V2 is the maintained TypeScript client; SDK V1 is end-of-life | Keep port only with source-revision comments, owner/discriminator/PDA checks and golden quote tests. Use SDK V2 as a parity oracle, not a second live quote source. |
| Pump bonding curve | Local Rust adapter with manual state decoding, PDA derivation, fee math and instruction builder; no Pump SDK dependency | Pump's public docs list first-party TypeScript `@pump-fun/pump-sdk 4.1.0`, `@pump-fun/pump-swap-sdk 2.1.0`, and Rust `pump-rust-client 0.4.1`; current fee-tier and v3 trade changes are documented upstream | Treat current adapter as a deliberately restricted subset, not complete Pump support. Add a pinned official Rust/TS parity harness before enabling new curve modes. Reject unsupported mayhem/cashback/holder-reward/non-SOL modes until exact parity is proven. |
| Kamino kLend | Official `klend-interface 0.12.0`, pinned to `c3258aaab68c1820fb0e34cab33d0d5e09ebf118`; used for flash-borrow/repay instruction builders and protocol Fraction math | Upstream `main` is `0.13.0`, requires Rust 1.89 and Solana 4.1-era types | Keep 0.12.0 until a dedicated upgrade proves account metas, fee math, reserve decoding and transaction compilation against the newer type line. Flash borrow/repay remain top-level instructions. |
| Yellowstone gRPC | Lockfile contains `yellowstone-grpc-client/proto 9.0.0` from `v9.0.1+solana.2.3.8`; feature is optional and not the current default feed path | Upstream current workspace has moved to v17-era clients and Solana 4.5/6.0 types; upstream workspace license is AGPL-3.0 | Keep disabled/optional per deployment constraints. Do not upgrade or enable without explicit infrastructure and AGPL review. WebSocket + public RPC remains the supported current path. |
| Orca Whirlpools | Not in the active workspace/runtime; prior removal/disablement is intentional | Orca now publishes modular Rust, TypeScript Kit, low-level and Core quote SDKs | Do not re-add until dependency/license review and a separately tested adapter/parity plan are approved. |

## Correct implementation path

### 1. State ingestion and exact quotes

- WebSocket updates must be normalized with pubkey, owner, slot, write version (or explicitly marked unavailable), provider identity and receive timestamp.
- The scanner must apply updates to the canonical `AccountStore`; it must not merely classify updates and invalidate route counters.
- Quote workers must consume immutable coherent snapshots. Do not share a mutable HashMap or rebase old account slots to the latest slot without a confirmed subscription-continuity proof.
- HTTP `getMultipleAccounts` is for bootstrap, missing-dependency hydration and recovery after a feed gap—not per-candidate polling in the hot path.
- A missing required account, owner mismatch, PDA mismatch, incoherent slot set, stale state or fork uncertainty must reject the quote. Optional accounts may be absent only when the protocol/SDK explicitly models them as optional.
- Dynamic TickArray/BinArray dependencies must be discovered from the pool's current bitmap/extension and swap direction, not a fixed arbitrary list. A bounded prefetch set may optimize transport but cannot silently truncate the quote walk.

### 2. Quote and instruction parity

For every active venue, maintain three separate tests:
1. **Math parity:** exact-in amount, fee components, rounding direction, transfer fees and output against the official SDK/program source.
2. **Account parity:** required/optional accounts, PDAs, owner, mint, authority, bitmap/tick/bin traversal and remaining-account ordering.
3. **Instruction parity:** discriminator, encoded args, ordered AccountMeta keys, signer/writable flags, top-level borrow/repay order and on-chain min-out/min-profit guards.

Never call an analytical curve approximation an executable quote. It is only a candidate filter. Final profitability must use exact route quotes and all costs: DEX fees, Token-2022 transfer fees, flash-loan fee, priority fee, Jito tip, ATA/rent when applicable, and a safety margin.

### 3. Upgrade policy

- Pin all Git dependencies by immutable commit and all CI npm SDKs by exact version.
- Before bumping an SDK: inspect changelog/IDL/layout changes, MSRV, Anchor/Solana type graph, license, PDA seeds, fee/rounding changes and account ordering.
- Do not add a new SDK as a runtime dependency just to use its quote math. Prefer an offline parity harness where type compatibility or licensing is uncertain.
- Do not upgrade Anchor, Solana, Meteora commons, Kamino interface or Yellowstone in one commit. Each upgrade needs its own branch and complete CI evidence.

## Primary upstream references

- Raydium CLMM PoolState source: https://github.com/raydium-io/raydium-clmm/blob/master/programs/amm/src/states/pool.rs
- Raydium SDK V2 npm: https://www.npmjs.com/package/@raydium-io/raydium-sdk-v2
- Raydium SDK V2 integration docs: https://docs.raydium.io/sdk-api/typescript-sdk
- Meteora DLMM Rust integration: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- Meteora DAMM v2 Rust quote library: https://github.com/MeteoraAg/docs/blob/main/developer-guides/damm-v2/rust-integration/library.mdx
- Meteora DAMM v2 SDK: https://github.com/MeteoraAg/damm-v2-sdk
- Pump first-party SDK/IDL guide: https://pumpdocs.fun/docs/sdks
- Pump public SDK version notes: https://github.com/pump-fun/pump-public-docs
- Kamino kLend interface: https://github.com/Kamino-Finance/klend/tree/master/libs/klend-interface
- Orca Whirlpools SDK overview: https://orca-so.github.io/whirlpools/ts/index.html
