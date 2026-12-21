# Solana HFT SDK and protocol integration audit

**Audit date:** 2026-12-21  
**Repository:** `mohamedazooz/SOLANA-HFT`

## Policy

No floating dependencies in execution paths. A newer version is not automatically a safe upgrade. Prove account-layout, PDA, quote, instruction-meta, Solana type, MSRV and license compatibility first.

## Current inventory and decisions

| Protocol / SDK | Current repo use | Upstream finding | Decision |
|---|---|---|---|
| Solana RPC / WebSocket | Solana 2.x client/pubsub crates for ingestion and coherent `getMultipleAccounts` snapshots | Official Agave/Solana 2.x crate line | Keep v2 at runtime ingestion boundary. Preserve slot/provider provenance and exact same-context slot across multi-batch snapshots. |
| Solana transaction v1 | Solana 4.x message/transaction/keypair/instruction aliases isolated in `arb-tx` | Newer transaction crate family | Keep isolated; do not spread v4 types into protocol adapters. |
| Anchor / SPL Token | Anchor 0.31.x and multiple SPL Token / Token-2022 generations in lockfile | Newer Meteora/Kamino upstreams use newer Anchor/Solana types | Keep current pins. Resolve token program from on-chain mint owner or pool flag; validate vault owner, mint, authority and supported extensions. |
| Meteora DLMM | `commons 0.3.3`, pinned to `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1`; fee math, bin-array traversal, PDA helpers and quote | Official docs continue to recommend `commons`; newer upstream releases exist | Keep immutable pin now. Evaluate upgrade separately with bin traversal, Token-2022, dynamic-fee and golden quote parity. |
| Meteora DAMM v2 | Local Rust adapter/math; no official Rust quote crate linked as runtime dependency | Official `damm-v2/rust-sdk` + `cp-amm` provide exact-in, exact-out and partial-fill quote helpers | Add offline parity harness pinned to same upstream revision as `cp-amm`; do not mix its Solana types into runtime without a migration. |
| Raydium CLMM | Local Rust decoder/tick math; official SDK V2 used in CI parity | Official `raydium-clmm` source confirms `seed_index` participates in customizable-v2 pool PDA; SDK V2 pin `0.2.88-alpha` | Keep SDK CI-only. Validate owner, discriminator, PDA (including nonzero seed index), config, mint, vault, TickArray, bitmap extension and observation. |
| Raydium CPMM | Local Rust port of official `raydium-cp-swap` state/fee/constant-product logic | Raydium SDK V2 is maintained; SDK V1 is legacy | Keep port with upstream source revision and PDA/account/fee parity tests. Use SDK V2 as oracle, not a second production quote source. |
| Pump bonding curve / PumpSwap | Local Rust adapter with bounded state/fee/instruction support | First-party `@pump-fun/pump-sdk`, `@pump-fun/pump-swap-sdk`, Rust `pump-rust-client` and public IDLs | Current adapter is a supported subset, not full parity. Add pinned SDK golden tests for PDA, fee tiers, account ordering and instruction bytes before enabling new v3/cashback/mayhem modes. |
| Kamino kLend | Official `klend-interface 0.12.0`, pinned to `c3258aaab68c1820fb0e34cab33d0d5e09ebf118`; flash borrow/repay builders | `0.13.0` is available but requires Solana 4.x type line; 0.12 is compatible with Solana 2.x | Keep 0.12 until a dedicated migration proves reserve layout, fee math, metas and transaction compilation. Borrow/repay remain in one atomic transaction. |
| Yellowstone gRPC | Optional dependency, not active deployment feed | New versions have moved to newer Solana type graph and infrastructure/licensing implications | Keep disabled/optional under current public WS + public RPC constraint. |
| Orca Whirlpools | Not active in current runtime | Official Rust and TypeScript SDK families are available | Do not re-add implicitly. Require separate license, dependency, quote-parity and transaction-meta review. |

## Correct account and live-state path

### Account identity and ownership

Every adapter must verify:
1. Account exists and its pubkey equals the requested key.
2. Program-owned state accounts have the expected owner and discriminator.
3. Token accounts have the token-program owner declared by the pool/mint, correct mint, correct authority, initialized state and supported extensions.
4. Every derivable protocol PDA matches the requested account key.
5. Child accounts bind to the parent pool (TickArray/BinArray/bitmap/oracle/observation/reserve).
6. Unknown enum values, unsupported layouts and ambiguous ownership fail closed.

### Scanner and snapshot path

- WS updates carry pubkey, owner, slot, write version when available, provider and receive time.
- Apply WS updates to canonical `AccountStore`; do not only classify events or invalidate route counters.
- Quote workers consume immutable coherent snapshots, never a shared mutable map.
- Live bundles require every required key on a confirmed healthy subscription and a Clock account matching the observed head.
- HTTP `getMultipleAccounts` is for bootstrap, missing dependency hydration and explicit recovery. Each batch includes Clock; multi-batch results must share the exact context slot.
- Reject HTTP snapshots if the store is uncertain, RPC context is too far behind the live head, or same-slot bytes conflict with a chain-provider update. Never quote through a WS disconnect.
- Optional accounts may be absent only when the official protocol/SDK models them as optional. Required accounts are never silently dropped.

### Quote and instruction parity

Maintain independent tests per venue:
- **Math:** exact-in/out, rounding, fee splits, dynamic fees, transfer fees, protocol/creator fees and partial-fill semantics.
- **Accounts:** owner, discriminator, PDA seeds, pool/mint/vault/authority relationships, tick/bin traversal and remaining-account order.
- **Instruction:** discriminator, serialized args, AccountMeta order, signer/writable flags, flash borrow/repay order and on-chain min-out/min-profit protections.

An analytical curve is only a candidate filter. Executable quotes use exact state and exact protocol math. Net profitability includes DEX fees, Token-2022 transfer fees, flash-loan fee, network fee, priority fee, Jito tip, rent/ATA costs when applicable and a safety margin.

## Upgrade gates

Before changing an SDK:
1. Pin immutable git commit or exact package version.
2. Read upstream changelog, IDL and account layouts.
3. Compare PDA seeds, account order, discriminators, fee rounding and dynamic-fee semantics.
4. Check Rust MSRV, Solana/Anchor/SPL type compatibility and features.
5. Review license and transitive dependency policy.
6. Run golden quote, account-key, instruction-meta, devnet simulation and full CI tests.
7. Upgrade one protocol family at a time; never batch-upgrade Solana, Anchor, Meteora and Kamino.

## Primary upstream references

- Raydium CLMM PoolState: https://github.com/raydium-io/raydium-clmm/blob/master/programs/amm/src/states/pool.rs
- Raydium CLMM instructions: https://github.com/raydium-io/raydium-docs-v1/blob/main/products/clmm/instructions.mdx
- Raydium SDK V2: https://www.npmjs.com/package/@raydium-io/raydium-sdk-v2
- Meteora DLMM Rust integration: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/rust-integration/library.mdx
- Meteora DLMM accounts and PDA map: https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/program/accounts.mdx
- Meteora DAMM v2 Rust quote SDK: https://github.com/MeteoraAg/docs/blob/main/developer-guides/damm-v2/rust-integration/library.mdx
- Meteora DAMM v2 program: https://github.com/MeteoraAg/damm-v2
- Pump first-party SDKs and IDLs: https://pumpdocs.fun/docs/sdks
- Kamino kLend compatibility: https://docs.rs/crate/klend-interface/latest
- Yellowstone gRPC: https://github.com/rpcpool/yellowstone-grpc
- Orca Whirlpools SDKs: https://orca-so.github.io/whirlpools/
