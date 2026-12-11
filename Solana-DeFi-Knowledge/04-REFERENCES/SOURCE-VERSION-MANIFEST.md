# Upstream Source and Version Pin Manifest

**Research date:** 2026-12-10  
**Purpose:** reproducible source baseline for the DLMM Pro, DAMM v1 and Kamino integrations.  
**Rule:** never infer a program deployment version from an SDK package version. They are separate release streams.

## Meteora DLMM Pro

| Component | Observed version / identity | Immutable source reference |
|---|---|---|
| TypeScript SDK | `@meteora-ag/dlmm-pro-sdk 0.1.4` | `MeteoraAg/dlmm-pro-sdk@908b1d8c46c26b86b0b42ad3ce2a6db787a238a8` |
| Rust off-chain library | `dlmm-pro-commons 0.1.1`, `publish = false` | Official Rust guide explicitly documents `rev = 6c8ab97c3451f6801bce623a887e9add80b78d4e`; same repository |
| Current inspected repository HEAD | commit dated 2026-11-25 | `908b1d8c46c26b86b0b42ad3ce2a6db787a238a8` |
| Program IDL metadata | `dlmm_pro 0.1.0` | `commons/idls/dlmm_pro.json`, blob `09be9ab9bb56a96bdd47dcb6794c52fb29c89d2e` |
| Access registry IDL | `access_registry 0.1.0` | `src/idl/access-registry/access_registry.json`, blob `d6368c98eb4cbc1b036077aa3f6feb17b4a5ca25` |
| Program release noted by Rust README | DLMM Pro `0.1.0`, mainnet deployment source commit abbreviated `310b5ba` | SDK `commons/README.md` |
| Access registry deployed fixture | source commit abbreviated `d542263` | SDK `commons/README.md` |

Program IDs:
- DLMM Pro (mainnet and devnet): `dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n`
- Access registry: `regUFehW9oycnaV2auYyfqyYjKG1W1uLNT7rtUeemQr`

IDL inventory at the inspected source:
- DLMM Pro: 40 instructions, 9 accounts, 77 types, 51 errors.
- Access registry: 4 instructions, 2 accounts, 2 types, 1 error.

The SDK package version 0.1.4 does **not** mean the deployed program is version 0.1.4. The inspected IDL metadata and Rust fixture documentation identify the program as 0.1.0. Keep the program, IDL, TS SDK and Rust commons pins separate in Cargo/npm lockfiles.

## Meteora DAMM v1 (legacy Dynamic AMM)

| Component | Observed version / identity | Immutable source reference |
|---|---|---|
| Repository | `MeteoraAg/damm-v1-sdk` | HEAD `5386170f55d32deed0b4a128a36fd6a34d339610` (2026-11-05) |
| Historical SDK sync release | DAMM v1 SDK `0.5.7` | release/sync commit `83302f8a200fa9c37ee94aba9839163c8a9b8f52` |
| Quote crate | `dynamic-amm-quote`, workspace version `0.0.6`, not published | `dynamic-amm-quote/Cargo.toml` at HEAD |
| Program crate | `dynamic-amm 0.6.1` | `programs/dynamic-amm/Cargo.toml` at HEAD |
| Quote test fixture | `cargo test -p dynamic-amm-quote test_quote` | `dynamic-amm-quote/tests/test_quote.rs`, blob `c89478e12015c0e9ebdee74c7762910354d499d1` |

Program IDs:
- Production Dynamic AMM: `Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB`
- Staging build: `ammbh4CQztZ6txJ8AaQgPsWjd6o7GhmvopS2JAo5bCB`

The current repository's program crate uses Anchor 0.28.0 and Solana 1.16.0. The quote crate pulls in dynamic-vault code and stable-swap/depeg dependencies. Do not mix this legacy dependency stack with the current DLMM Pro or Kamino toolchain without isolation.

IDL note: `idls/dynamic_amm.json` and `target/idl/dynamic_amm.json` were not present at the inspected repository ref. The repository contains the Rust program source and generated/typed client material, but a canonical standalone DAMM v1 IDL has not yet been captured. Generate it from the pinned source/toolchain or locate an official published artifact before claiming IDL completeness.

## Kamino KLend

| Component | Observed version / identity | Immutable source reference |
|---|---|---|
| TypeScript SDK | `@kamino-finance/klend-sdk 13.0.3` | `Kamino-Finance/klend-sdk@6a26d6f1b5afb29953ffd139ee8c0c4ca5f26ce6` |
| KLend program | `kamino_lending 1.28.1` | `Kamino-Finance/klend@c3258aaab68c1820fb0e34cab33d0d5e09ebf118` (2026-12-02) |
| Rust interface | `klend-interface 0.12.0` release recorded in the program repo history | Same pinned program repo commit; source under `libs/klend-interface` |
| KLend IDL | 66 instructions, 10 accounts, 34 types, 186 errors | `src/idl/klend.json`, blob `fb1ee7de1a15040fc0d0c92b489d1e67e3fa70ff` |
| KVault IDL | 26 instructions, 4 accounts, 20 types, 66 errors | `src/idl/kvault.json`, blob `9fd9288ae12e899bd75731469b2f6746f2e6c3e5` |

Program ID (mainnet and devnet according to the official program README):
- KLend: `KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD`

The KLend program workspace uses Anchor 0.29.0 and Solana `~1.17.18`. The KLend TypeScript SDK package has a different dependency baseline and version lifecycle; pin it independently. The SDK README recommends fetching the current slot once and passing it into action builders to avoid inconsistent slot reads within one workflow.

Flash-loan instruction names in the captured KLend IDL:
- `flashBorrowReserveLiquidity`
- `flashRepayReserveLiquidity`

Do not infer that the entire flash-loan transaction is safe merely because both instructions exist. Validate the required instruction ordering/index relationship, reserve liquidity, fee calculation, token-program behavior, transaction size and final simulation against the exact program version.

## Lockfile and provenance policy

1. Pin Git dependencies by full commit SHA, never by `main`, `master` or a moving branch.
2. Pin npm packages exactly in the lockfile; record the resolved tarball/integrity and SDK commit separately.
3. Store the exact IDL bytes used for code generation and record their Git blob SHA.
4. Record deployed program ID, cluster, program-data deployment slot/hash where available, and IDL metadata version separately.
5. Re-run IDL/codegen and account/instruction compatibility tests whenever any source pin changes.
6. A Git blob SHA identifies file contents; it is not the commit SHA.
7. A documentation capture is not proof that a specific program deployment matches the captured source. Verify deployment provenance independently.

## Known gaps

- DAMM v1 standalone canonical IDL has not yet been found at the inspected source revision.
- DLMM Pro's published IDL does not describe all variable-length account tails; use the documented dynamic parsers.
- No immutable deployed-program binary hash/upgrade-authority verification has been recorded in this manifest yet.
- Kamino SDK commit and program commit are different snapshots and must be compatibility-tested before being used together.

Additional DAMM v1 IDL verification: the standard Anchor IDL PDA `7GcrfSznxDSJ8dLEq9sgRZT8KnJKtmjU2eCRfq7Gar3v` returned no account on Devnet slot 531676528 and Mainnet-Beta slot 479949121. No on-chain Anchor IDL was found at the canonical PDA.


### DLMM Pro lockfile provenance
- `pnpm-lock.yaml` at the pinned SDK commit: Git blob `7d5e3c869b0eca0fcfc111bee868022934cdc45b`; saved as `MeteoraAg-dlmm-pro-sdk-pnpm-lock.yaml`.
- Root `Cargo.toml`: blob `2a0cf800ee60e85452aa5922bb89eafd5335e886`.
- `commons/Cargo.toml`: blob `b4e960b79682eca90de09327a83508eb1feb664c`.
- `rust-toolchain.toml`: blob `0d8ed42d9e4cd6d78f21076f910625733202739a`.
- Windows local Rust test build is resolving and compiling the pinned crate workspace with installed stable Rust `1.100.0`; the repo's declared `rust-toolchain.toml` is separately preserved. The generated Cargo.lock will be recorded if the build completes.

DLMM Pro Rust workspace dependency constraints from the pinned manifests: root workspace declares Anchor `1.0.2` (current resolution compiled Anchor `1.1.2`), and the dev test stack pins LiteSVM/LiteSVM Token `0.15.2` with Agave `4.1.x` (`solana-transaction-context >=4.1.1,<4.2`). The commons crate is `publish = false`; import it by pinned Git revision and isolate its dependency graph from the main HFT workspace until compatibility is verified.

Generated Cargo.lock copied from the exact DLMM Pro source checkout after dependency resolution: SHA-256 `80048CBB442B6050BE432D73C9380571337746BF6FDB34E01756BF2AED0EB4AE`, file `MeteoraAg-dlmm-pro-sdk-Cargo.lock`. The source pins Rust `1.94.0`, but rustup could not complete the 1.94.0 rustc component download on this machine; the successful 43-test run therefore used the installed stable Rust `1.100.0`. Exact-toolchain rerun remains pending.


## DAMM v1 canonical IDL — verified correction (2026-12-10)
The earlier note that no standalone IDL was present is superseded. The pinned official repository tree contains the canonical TypeScript-client IDL at `ts-client/src/amm/idl.json`:
- Source commit: `MeteoraAg/damm-v1-sdk@5386170f55d32deed0b4a128a36fd6a34d339610`.
- Git blob SHA: `3579871748f8b0a8088c619d4347e420aa007f01`.
- Local machine-readable capture: `04-REFERENCES/MeteoraAg-damm-v1-sdk-ts-client-src-amm-idl.json`.
- Program address: `Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB`.
- IDL metadata: name `amm`, version `0.5.7`, spec `0.1.0`, description `Mercurial Dynamic AMM`.
- Parsed inventory: 30 instructions, 5 accounts, 37 types, 66 errors.

Do not confuse the IDL/program metadata version 0.5.7 with the current TypeScript package version `@meteora-ag/dynamic-amm-sdk 2.0.0`. The current TS client package declares Anchor `0.31.1`; the Rust on-chain program crate at this same source ref declares Anchor `0.28.0` and Solana `1.16.0`. These are distinct compatibility layers. Lockfiles are captured separately: TS pnpm lock Git blob `799640ab3d50834d33dfcaf31b854cc14b4025ad`; Rust Cargo.lock blob `7b2bf0c27f955a8659308425cd18573d140747c5`.

The earlier Devnet Anchor IDL PDA lookup returning no account does not invalidate this official off-chain IDL file. It only establishes that the standard on-chain Anchor IDL PDA was not populated at the checked cluster slots.


## Kamino SDK exact package and lockfile provenance (2026-12-10)
- Exact SDK source: `Kamino-Finance/klend-sdk@6a26d6f1b5afb29953ffd139ee8c0c4ca5f26ce6`.
- Package: `@kamino-finance/klend-sdk 13.0.3`, package.json Git blob `2747a33188ec97d29518afc89120654a045a5e2c`.
- Yarn v1 lockfile Git blob `68a46b40568e1571a517699358963a2665ca9f8a`, SHA-256 of saved bytes `DF9AE2B3E88B97B060C65AC22DFA25F915151AF8D97F103E9DBF59B3C83C1944`.
- The SDK package manifest uses ranges, not exact pins: Anchor `^0.28.0`, Solana Kit `^2.3.0`, Farms SDK `^3.2.25`, KLiquidity SDK `^11.0.3`, Scope SDK `^10.1.0`. Use yarn.lock for exact transitive resolution; do not treat package.json ranges as resolved versions.
- Exact IDLs remain separate from SDK package version: KLend 66 instructions/10 accounts/34 types/186 errors; KVault 26/4/20/66.
- Saved sources: `Kamino-Finance-klend-sdk-package.json`, `Kamino-Finance-klend-sdk-yarn.lock`, and both IDL JSON files.


## Final exact-byte hashes for latest source additions

### DAMM v1 at `MeteoraAg/damm-v1-sdk@5386170f55d32deed0b4a128a36fd6a34d339610`
| File | Git blob SHA | Local SHA-256 |
|---|---|---|
| `ts-client/src/amm/idl.json` | `3579871748f8b0a8088c619d4347e420aa007f01` | `9529F39319EABFAC4C9A3C5A05745D190ECCDD9D121087CEFBC887DF25F7E3CC` |
| `ts-client/package.json` | `4c7e33aa3028603cf478c3efdff286759d29b5dd` | `75A4DF9FE4AB314BE68E43BF1D218992445E6AF98935E13405C2DB2C2E13E0ED` |
| `ts-client/pnpm-lock.yaml` | `799640ab3d50834d33dfcaf31b854cc14b4025ad` | `AD800106116D46C79800350DDBE7B22E14F9A9A8FCBBA6BE2AAB4183BFAB0910` |
| `Cargo.lock` | `7b2bf0c27f955a8659308425cd18573d140747c5` | `456631691622EDBA772E0DFD6D6A01EC22EDE4D9BD4605C794A65AF92AAFB5D6` |

IDL JSON parsed successfully: program address `Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB`, metadata `amm@0.5.7`, 30 instructions, 5 accounts, 37 types, 66 errors. Current TS package is `@meteora-ag/dynamic-amm-sdk@2.0.0` and declares Anchor `0.31.1`; program crate remains `dynamic-amm 0.6.1`, Anchor `0.28.0`, Solana `1.16.0`.

### Kamino KLend SDK at `Kamino-Finance/klend-sdk@6a26d6f1b5afb29953ffd139ee8c0c4ca5f26ce6`
| File | Git blob SHA | Local SHA-256 |
|---|---|---|
| `package.json` | `2747a33188ec97d29518afc89120654a045a5e2c` | `498E3B904C637CF87787BC80194FB8E55DC0A3E1CB4000CC6B7F83479E40FFCA` |
| `yarn.lock` | `68a46b40568e1571a517699358963a2665ca9f8a` | `DF9AE2B3E88B97B060C65AC22DFA25F915151AF8D97F103E9DBF59B3C83C1944` |

Additional pinned SDK flash-loan sources saved: generated borrow/repay builders, swap flash-borrow selection helper, leverage flash-borrow sizing, action types and example transaction.

## Test environment blockers
- Exact Rust 1.94.0 toolchain install/re-run attempted; rustup rolled back because the rustc component download failed DNS resolution for `static.rust-lang.org`. The successful 43-test DLMM Pro Rust run remains under installed stable Rust 1.100.0.
- DAMM v1 checkout for `cargo test -p dynamic-amm-quote test_quote --locked` attempted at the pinned commit but GitHub fetch failed with connection reset / early EOF before checkout. No DAMM v1 Rust test result is claimed.
