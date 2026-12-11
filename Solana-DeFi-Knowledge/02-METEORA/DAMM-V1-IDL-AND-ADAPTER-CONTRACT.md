# DAMM v1 — Canonical IDL Contract and Adapter Notes

## Source identity

- Repository: `MeteoraAg/damm-v1-sdk`
- Pinned commit: `5386170f55d32deed0b4a128a36fd6a34d339610`
- Canonical SDK IDL path: `ts-client/src/amm/idl.json`
- IDL Git blob: `3579871748f8b0a8088c619d4347e420aa007f01`
- Program: `Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB`
- IDL metadata: `amm 0.5.7`, spec `0.1.0`, description `Mercurial Dynamic AMM`
- Parsed ABI inventory: 30 instructions, 5 account types, 37 defined types, 66 errors.
- Current TS package manifest: `@meteora-ag/dynamic-amm-sdk 2.0.0`, Anchor dependency `0.31.1`.
- Rust on-chain crate: `dynamic-amm 0.6.1`, Anchor `0.28.0`, Solana `1.16.0`.
- Keep IDL metadata, TypeScript package and on-chain Rust crate versions separate.

## Main pool account

IDL `Pool` struct includes:
- LP mint; token A/B mints.
- A/B vault addresses and A/B vault LP token accounts.
- A vault LP bump and enabled flag.
- Protocol token A/B fee accounts and fee update timestamp.
- `PoolFees`, `PoolType`, stake pool reference, total locked LP.
- Bootstrapping configuration, partner information, tracked LP mint supply, padding and `CurveType`.

The `PoolFees` struct stores separate trade fee and protocol trade fee numerators/denominators. The adapter must preserve those fee fields as distinct accounting components and verify the exact quote implementation's treatment; do not infer protocol fee as an additional fee if it is already carved out of the trade fee.

## Curve families

IDL `CurveType`:
- `ConstantProduct`
- `Stable`, carrying amplification coefficient, token multipliers, depeg information and last amplification update timestamp.

Stable-pool quoting is not interchangeable with constant-product quoting. The `TokenMultiplier` stores token A/B multipliers and a precision factor; `Depeg` stores base virtual price, cache update timestamp and depeg type. LST/staking-token pools therefore need fresh depeg/virtual-price inputs and slot-aware cache state.

The quote adapter must branch on the actual pool curve and preserve the normalization and depeg rules in the pinned `dynamic-amm-quote` source. Never treat every DAMM v1 pool as plain (x*y=k).

## Swap instruction ABI

IDL instruction: `swap`
- Discriminator: `[248,198,158,145,225,117,135,200]`.
- Arguments: `in_amount: u64`, `minimum_out_amount: u64`.
- Account order:
  1. pool (writable)
  2. user_source_token (writable)
  3. user_destination_token (writable)
  4. a_vault (writable)
  5. b_vault (writable)
  6. a_token_vault (writable)
  7. b_token_vault (writable)
  8. a_vault_lp_mint (writable)
  9. b_vault_lp_mint (writable)
  10. a_vault_lp (writable)
  11. b_vault_lp (writable)
  12. protocol_token_fee (writable)
  13. user (signer)
  14. vault_program
  15. token_program

The swap instruction takes an input amount and minimum output, with direction inferred from the source/destination token accounts. The account list includes both vaults and vault LP infrastructure; do not confuse this with DAMM v2 or DLMM account contracts.

## Relevant instruction groups

The 30 IDL instructions include:
- Liquidity: `add_balance_liquidity`, `add_imbalance_liquidity`, `bootstrap_liquidity`, `remove_balance_liquidity`, `remove_liquidity_single_side`.
- Swaps: `swap`.
- Pool creation: permissionless/permissioned constant-product and configurable pool initialization variants.
- Fees: `claim_fee`, `claim_protocol_fee2`, `partner_claim_fee`, `withdraw_protocol_fees`, `zap_protocol_fee`, `set_pool_fees`.
- Admin/operations: enable/disable pool, curve override, vault whitelist, activation-point update, config/operator account management.
- Locking: create lock escrow, lock, move locked LP.

Use the exact machine-readable IDL for the complete argument/account list, not this summary.

## Important errors for quote/execution adapters

The 66-error enum includes:
- `MathOverflow`, `InvalidFee`, `InvalidInvariant`, `FeeCalculationFailure`, `ExceededSlippage`, `InvalidCalculation`, `ZeroTradingTokens`, `ConversionError`.
- Pool and vault state failures: `InvalidVaultAccount`, `InvalidVaultLpAccount`, `PoolDisabled`, `InvalidPoolType`, `InvalidDepegInformation`, `InvalidTokenMultiplier`.
- Curve/stable-specific: `InvalidAmplification`, `MisMatchedCurve`, `NonUpdatableCurve`, `InsufficientSnapshot`, `InvalidDepegInformation`.
- Activation/launch restrictions: `InvalidActivationType`, `InvalidActivationPoint`, `PreActivationSwapStarted`, `UnableToModifyActivationPoint`.
- Remaining-account and Token-2022/account routing concerns: `InvalidRemainingAccountsLen`, `InvalidRemainingAccounts`, `IncorrectATA`, `InvalidZapAccounts`.

Do not silently downgrade these to generic insufficient-liquidity errors. Preserve program error code and route rejection reason.

## Versioned artifacts saved

- IDL JSON: `MeteoraAg-damm-v1-sdk-ts-client-src-amm-idl.json`.
- TS package manifest: `MeteoraAg-damm-v1-sdk-ts-client-package.json`.
- TS pnpm lockfile: `MeteoraAg-damm-v1-sdk-ts-client-pnpm-lock.yaml`.
- Rust workspace Cargo.lock: `MeteoraAg-damm-v1-sdk-Cargo.lock`.
- Rust quote test source: `MeteoraAg-damm-v1-sdk-dynamic-amm-quote-tests-test_quote.rs`.
- Program entrypoint: `MeteoraAg-damm-v1-sdk-programs-dynamic-amm-src-lib.rs`.

Git blob SHAs and SHA-256 values are in `SOURCE-VERSION-MANIFEST.md`.

## Test status

The official Rust quote test source is captured and the documented command is `cargo test -p dynamic-amm-quote test_quote --locked`. A pinned checkout attempt failed before compilation because the remote Git fetch connection reset; therefore **no DAMM v1 Rust test result is claimed** in this report. Retry from a stable network and preserve the test output. The source test file is not a substitute for a completed test run.
