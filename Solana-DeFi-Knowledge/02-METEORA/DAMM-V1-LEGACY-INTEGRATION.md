# DAMM v1 Legacy Integration

## Identity and version boundary

- Program ID: `Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB`.
- Staging program ID: `ammbh4CQztZ6txJ8AaQgPsWjd6o7GhmvopS2JAo5bCB`.
- Official repository: `MeteoraAg/damm-v1-sdk`.
- Current inspected source commit: `5386170f55d32deed0b4a128a36fd6a34d339610`.
- Quote crate: `dynamic-amm-quote`, workspace version `0.0.6`.
- Program crate: `dynamic-amm 0.6.1`.
- SDK sync release commit: `83302f8a200fa9c37ee94aba9839163c8a9b8f52` (0.5.7 sync).
- Program source uses Anchor 0.28.0 and Solana 1.16.0.

## What is included in this knowledge base

- Legacy developer guide and DAMM v1 instructions.
- Constant-product and stable-pool formulas, implementation limits and fee/APY calculations.
- Rust program entrypoint and quote crate manifests.
- Official quote test source, including its documented command:
  `cargo test -p dynamic-amm-quote test_quote`.

The quote crate includes dynamic-vault integration and stable-swap/depeg helpers. Do not assume every pool uses a plain constant-product curve: stable pools, LST/depeg paths, vault accounting and pool-specific fees require separate quote branches.

## Program IDL status

A canonical standalone DAMM v1 IDL file was not found at the inspected repository paths `idls/dynamic_amm.json` or `target/idl/dynamic_amm.json`. The source repository does contain the Rust program. Until a pinned Anchor build emits an IDL or an official published IDL is found, treat the account/instruction interface as source-derived and not as an independently captured IDL artifact.

## Integration constraints

1. Keep DAMM v1 as a legacy adapter; do not map it to DAMM v2 structures.
2. Separate stable-pool and constant-product quote paths.
3. Track dynamic-vault/depeg inputs and their source slot.
4. Preserve pool fee and any vault/stable-swap adjustments as separate ledger entries.
5. Use the source-pinned quote crate as a reference implementation, then differential-test it against the on-chain program.
6. Do not copy its Anchor 0.28 / Solana 1.16 dependency stack into the current HFT workspace globally; isolate or port only after compatibility tests.

## Evidence

- Official DAMM v1 guide: https://docs.meteora.ag/developer-guides/damm-v1
- Official DAMM v1 formulas: https://docs.meteora.ag/legacy-products/damm-v1/damm-v1-formulas
- Official DAMM v1 instructions: https://docs.meteora.ag/developer-guides/damm-v1/program/instructions
- Official source: https://github.com/MeteoraAg/damm-v1-sdk/tree/5386170f55d32deed0b4a128a36fd6a34d339610


## On-chain IDL PDA check
The Anchor IDL PDA derived from `["anchor:idl"]` under the production program ID is `7GcrfSznxDSJ8dLEq9sgRZT8KnJKtmjU2eCRfq7Gar3v`. A live `getAccountInfo` returned no account at this address on both Devnet (slot 531676528) and Mainnet-Beta (slot 479949121). This does not rule out an off-chain published IDL artifact, but it confirms the standard Anchor IDL account is not available at that PDA on either checked cluster. The standalone IDL remains pending generation from the pinned source or discovery of an official off-chain artifact.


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
