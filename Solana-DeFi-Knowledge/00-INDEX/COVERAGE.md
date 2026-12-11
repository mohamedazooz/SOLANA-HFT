# Documentation Coverage Ledger

Last expanded: 2026-12-10

## Discovered inventory (latest Firecrawl maps)
| Official documentation root | URLs reported | Status |
|---|---:|---|
| Kamino Build | 334 | Mapped; full scrape pending |
| Meteora Developer Guides | 134 | Mapped; full scrape pending |
| Meteora Core Products | 85 | Mapped; full scrape pending |
| **Total reported** | **553** | Root sets may overlap; not a deduplicated unique URL count |

Targeted maps also found DLMM Pro, DLMM, DAMM v1/v2, DBC, Dynamic Vault, Rust/Go integrations, TypeScript SDKs, events, errors, formulas and Token-2022 pages. A mapped URL is not a captured page.

## Confirmed official documentation captures: 46 pages

### Kamino — 11 pages
- 01-KAMINO/flash-loans.md
- 01-KAMINO/multiply.md
- 01-KAMINO/program-addresses.md
- 01-KAMINO/api-vs-sdk.md
- 01-KAMINO/developer-overview.md
- 01-KAMINO/borrow-user-obligation.md
- 01-KAMINO/multiply-flash-loans.md
- 01-KAMINO/kamino-klend-deposit-instructions.md
- 01-KAMINO/kamino-klend-borrow-instructions.md
- 01-KAMINO/kamino-klend-repay-instructions.md
- 01-KAMINO/kamino-rust-deposit-borrow.md

### Meteora — 35 pages
- 02-METEORA/dlmm-accounts.md
- 02-METEORA/dlmm-instructions.md
- 02-METEORA/dlmm-typescript-sdk-reference.md
- 02-METEORA/damm-v2-formulas.md
- 02-METEORA/damm-v2-token-2022.md
- 02-METEORA/dbc-sdk-reference.md
- 02-METEORA/dbc-program-instructions.md
- 02-METEORA/dlmm-formulas.md
- 02-METEORA/dlmm-token-2022.md
- 02-METEORA/dlmm-rust-library.md
- 02-METEORA/dlmm-rust-cpi.md
- 02-METEORA/damm-v2-accounts.md
- 02-METEORA/damm-v2-instructions.md
- 02-METEORA/damm-v2-rust-cpi.md
- 02-METEORA/damm-v2-sdk-getting-started.md
- 02-METEORA/dbc-formulas.md
- 02-METEORA/dbc-token-2022.md
- 02-METEORA/dynamic-vault-accounts.md
- 02-METEORA/dynamic-vault-instructions.md
- 02-METEORA/dynamic-vault-rust-library.md
- 02-METEORA/dynamic-vault-sdk-reference.md
- 02-METEORA/dlmm-pro-formulas.md
- 02-METEORA/dlmm-pro-rust-integration.md
- 02-METEORA/dlmm-pro-events.md
- 02-METEORA/dlmm-pro-typescript-sdk.md
- 02-METEORA/dlmm-pro-accounts.md
- 02-METEORA/dlmm-pro-instructions.md
- 02-METEORA/dlmm-pro-rust-cpi.md
- 02-METEORA/dlmm-pro-what-is.md
- 02-METEORA/meteora-dlmmpro-changelog-source.md
- 02-METEORA/meteora-dlmmpro-guide-source.md
- 02-METEORA/damm-v1-developer-guide.md
- 02-METEORA/damm-v1-instructions.md
- 02-METEORA/damm-v1-formulas.md
- 02-METEORA/damm-v1-implementation-limits.md
- 02-METEORA/damm-v1-fees-apy.md
- 02-METEORA/damm-v1-stable-pools.md

## Official repository/source captures
### DLMM Pro
- SDK repository README and source docs at `MeteoraAg/dlmm-pro-sdk@908b1d8c46c26b86b0b42ad3ce2a6db787a238a8`.
- TypeScript package manifest 0.1.4 and Rust commons Cargo manifest 0.1.1.
- Program IDL and Access Registry IDL saved in machine-readable JSON.
- State service, pool service, quote engine, Rust quote implementation, Rust toolchain and swap tests captured.

### DAMM v1
- Official SDK/program repository at `MeteoraAg/damm-v1-sdk@5386170f55d32deed0b4a128a36fd6a34d339610`.
- Rust quote/program Cargo manifests, program entrypoint and quote tests captured.
- Current standalone DAMM v1 IDL not yet found in the checked source paths.

### Kamino
- SDK at `Kamino-Finance/klend-sdk@6a26d6f1b5afb29953ffd139ee8c0c4ca5f26ce6`.
- Program/interface at `Kamino-Finance/klend@c3258aaab68c1820fb0e34cab33d0d5e09ebf118`.
- KLend and KVault IDLs saved as JSON.
- KLend program entrypoint, Rust interface manifest/README and flash-loan example captured.

### Existing sources
- Kamino KLend SDK README, program README, interface README, flash helper source and program entrypoint.
- Meteora DLMM SDK README and IDL.
- Meteora DBC program README, Rust exact-in/exact-out quote modules and transfer-fee helper.
- Meteora DAMM v2 IDL and program entrypoint.
- Meteora Dynamic Vault SDK README and IDL.
- Parallel research synthesis and protocol quote math synthesis.

## Validation performed
- Python previously validated the three original Meteora JSON IDLs.
- PowerShell parsed the expanded IDL set: DLMM Pro (40 instructions/9 accounts/77 types/51 errors), Access Registry (4/2/2/1), Kamino KLend (66/10/34/186), KVault (26/4/20/66).
- Live Devnet read-only RPC confirmed DLMM Pro, Access Registry, DAMM v1 and KLend program accounts exist and are executable.
- Live Devnet `getProgramAccounts` found 249 DLMM Pro Pool accounts by the saved Pool discriminator.
- No signed Devnet transaction or quote-vs-execution test has been completed.

## Not yet captured / pending
- Remaining Kamino docs: complete SDK API surface, all market/reserve state docs, oracle sources, liquidation/risk docs, complete examples and exact API references.
- Kamino program deployment binary hash/upgrade authority and generated IDL provenance.
- DLMM Pro: remaining examples, all account/event/error pages beyond those captured, IDL/deployed-binary provenance and exact deployment slot/hash.
- DAMM v1: canonical standalone IDL and broader source-level account/instruction references.
- DBC and Dynamic Vault: complete account/event/error/IDL/source provenance and all TS/Rust examples.
- Other helper products (Alpha Vault, Presale Vault, Dynamic Fee Sharing, Zap, Stake2Earn) if the scope includes every developer portal product.
- Full URL-by-URL inventory export, deduplication and per-page status tracking.
- Pin all transitive Git dependencies and package lockfiles for any code used in SOLANA-HFT.
- Complete Devnet quote, simulation and funded disposable-wallet execution tests.

## Classification policy
- OFFICIAL_DOCUMENTED
- SOURCE_CODE_VERIFIED
- DERIVED_FORMULA
- ENGINEERING_RECOMMENDATION
- UNVERIFIED_VERSION_SENSITIVE

## Counting policy
A page is “captured” only after Firecrawl returned actual page content and Remote Desktop Commander confirmed the file write. 404 placeholders/canonical pointers are not counted. A mapped URL is not a captured page. No claim of full-site coverage is made.


## Latest reproducibility and test addendum (2026-12-10)
- Added the DLMM Pro exact swap ABI/remaining-account contract and Kamino flash-borrow/repay account/index contract, verified against pinned IDL and Rust source.
- Added upstream DLMM Pro `pnpm-lock.yaml`, root/commons Cargo manifests and the generated `Cargo.lock`. Generated lock SHA-256: `80048CBB442B6050BE432D73C9380571337746BF6FDB34E01756BF2AED0EB4AE`.
- DLMM Pro Rust commons tests: **29 unit + 14 LiteSVM on-chain tests passed; 0 failures** under stable Rust 1.100.0. Exact Rust 1.94.0 toolchain install/re-run is pending.
- TypeScript `tsc --noEmit`: passed. Windows Vitest run: 46 tests passed; 17 suites blocked by missing `litesvm-win32-x64-msvc` native package (npm registry 404). WSL Linux dependency install timed out.
- Devnet quote smoke: passed for 0.001 WSOL → 849.179579 EVY9 on a real DLMM Pro pool. No live simulation or signed execution was completed because the public RPC faucet returned HTTP 410.
- Disposable Devnet signer prepared; waiting for at least 0.2 Devnet SOL (0.5 recommended) from the official faucet before simulation/execution.

Final structural verification: 131 files, 0 empty files, 10 JSON files parsed successfully, 110 local Markdown links checked and 0 broken links. The DAMM v1 standalone IDL remains absent at the inspected source paths and canonical Anchor IDL PDA on both checked clusters.


### DAMM v1 IDL correction
- Canonical off-chain IDL found in the pinned official SDK repository: `ts-client/src/amm/idl.json`.
- Program address `Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB`; metadata `amm 0.5.7`; 30 instructions, 5 accounts, 37 types, 66 errors.
- Captured as `04-REFERENCES/MeteoraAg-damm-v1-sdk-ts-client-src-amm-idl.json`, Git blob `3579871748f8b0a8088c619d4347e420aa007f01`.
- Also captured official DAMM v1 Rust `Cargo.lock`, TypeScript `pnpm-lock.yaml`, package manifest and quote tests.

### Kamino SDK lockfile completion
- Added pinned SDK `package.json` and full Yarn v1 lockfile at commit `6a26d6f1b5afb29953ffd139ee8c0c4ca5f26ce6`.
- Added exact package/blob hashes to `SOURCE-VERSION-MANIFEST.md`.


## Additional SDK and IDL source captures
- DAMM v1 official TypeScript-client IDL captured, parsed and SHA-256 verified (30/5/37/66 inventory); TS package 2.0.0 and pnpm lockfile captured; Rust Cargo.lock and quote test source captured.
- Kamino KLend SDK exact package manifest and complete Yarn v1 lockfile captured at pinned commit; generated flash borrow/repay builders, swap flash-borrow selection helper and leverage sizing sources captured.
- Added a dedicated Kamino flash-loan ABI/program contract and DAMM v1 IDL/adapter contract.

## Test execution blockers
- Exact Rust 1.94.0 toolchain install failed because rustup could not resolve/download `static.rust-lang.org`; DLMM Pro's 43 passing Rust tests remain verified under stable Rust 1.100.0.
- DAMM v1 quote test checkout failed at Git fetch (connection reset/early EOF), before compilation. No DAMM v1 test pass is claimed.


## 2026-12-11 clarification — separate SOLANA-HFT transaction proof

The DLMM Pro line above refers specifically to the DLMM Pro Devnet quote smoke and its lack of simulation/signed execution. It does not describe the separate SOLANA-HFT project. A current-main source audit found a historical finalized Devnet Kamino FlashBorrow → two Meteora DLMM swaps → FlashRepay transaction. See [SOLANA-HFT integration audit](../03-ARBITRAGE-HFT/SOLANA-HFT-FLASH-LOAN-INTEGRATION-AUDIT.md). No new transaction was submitted in this knowledge-base review.
