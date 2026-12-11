# meteora dlmmpro sdk repository

> Source: https://github.com/MeteoraAg/dlmm-pro-sdk
> Retrieved: 2026-12-10
> Evidence: official upstream source/documentation capture. See version manifest for immutable refs.

[Skip to content](https://github.com/MeteoraAg/dlmm-pro-sdk#start-of-content)

You signed in with another tab or window. [Reload](https://github.com/MeteoraAg/dlmm-pro-sdk) to refresh your session.You signed out in another tab or window. [Reload](https://github.com/MeteoraAg/dlmm-pro-sdk) to refresh your session.You switched accounts on another tab or window. [Reload](https://github.com/MeteoraAg/dlmm-pro-sdk) to refresh your session.

{{ message }}

## Repository navigation

![MeteoraAg](https://avatars.githubusercontent.com/u/126859799?s=60&v=4)

**[dlmm-pro-sdk](https://github.com/MeteoraAg/dlmm-pro-sdk)**

Public

- [Notifications](https://github.com/login?return_to=%2FMeteoraAg%2Fdlmm-pro-sdk) You must be signed in to change notification settings
- [Fork0 (0)](https://github.com/login?return_to=%2FMeteoraAg%2Fdlmm-pro-sdk)
- [Star2 (2)](https://github.com/login?return_to=%2FMeteoraAg%2Fdlmm-pro-sdk) You must be signed in to star a repository

## About

A Typescript SDK and Rust Commons Library for building tick-based concentrated liquidity positions on Meteora's DLMM Pro

### Topics

[meteora](https://github.com/topics/meteora) [meteora-dlmm-pro](https://github.com/topics/meteora-dlmm-pro)

### Resources

[Readme](https://github.com/MeteoraAg/dlmm-pro-sdk#readme-ov-file)

[MIT license](https://github.com/MeteoraAg/dlmm-pro-sdk#MIT-1-ov-file)

[Activity](https://github.com/MeteoraAg/dlmm-pro-sdk/activity)

[Custom properties](https://github.com/MeteoraAg/dlmm-pro-sdk/custom-properties)

### Stars

**2** stars

### Watchers

**0** watching

### Forks

[**0** forks](https://github.com/MeteoraAg/dlmm-pro-sdk/forks)

[Report repository](https://github.com/contact/report-content?content_url=https%3A%2F%2Fgithub.com%2FMeteoraAg%2Fdlmm-pro-sdk&report=MeteoraAg+%28user%29)

main

[**26** Branches](https://github.com/MeteoraAg/dlmm-pro-sdk/branches) [**0** Tags](https://github.com/MeteoraAg/dlmm-pro-sdk/tags)

[Go to Branches page](https://github.com/MeteoraAg/dlmm-pro-sdk/branches)[Go to Tags page](https://github.com/MeteoraAg/dlmm-pro-sdk/tags)

Go to file

Code

Open more actions menu

## Latest commit

[![dannxbt](https://avatars.githubusercontent.com/u/42776950?v=4&size=40)](https://github.com/dannxbt)[dannxbt](https://github.com/MeteoraAg/dlmm-pro-sdk/commits?author=dannxbt)

[Merge pull request](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/908b1d8c46c26b86b0b42ad3ce2a6db787a238a8) [#29](https://github.com/MeteoraAg/dlmm-pro-sdk/pull/29) [from MeteoraAg/fix/nodenext-types-and-tick-price](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/908b1d8c46c26b86b0b42ad3ce2a6db787a238a8)

Open commit detailssuccess

2 weeks agoNov 25, 2026

[908b1d8](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/908b1d8c46c26b86b0b42ad3ce2a6db787a238a8) · 2 weeks agoNov 25, 2026

## History

[82 Commits](https://github.com/MeteoraAg/dlmm-pro-sdk/commits/main/)

Open commit details

[View commit history for this file.](https://github.com/MeteoraAg/dlmm-pro-sdk/commits/main/) 82 Commits

## Folders and files

| Name | Name | Last commit message | Last commit date |
| --- | --- | --- | --- |
| [.github/workflows](https://github.com/MeteoraAg/dlmm-pro-sdk/tree/main/.github/workflows "This path skips through empty directories") | [.github/workflows](https://github.com/MeteoraAg/dlmm-pro-sdk/tree/main/.github/workflows "This path skips through empty directories") | [ci: drop OSV-Scanner where a native audit covers the lockfile](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/6984fa4fe4ca21f3764aad8d14632a682fea4472 "ci: drop OSV-Scanner where a native audit covers the lockfile") | last monthNov 4, 2026 |
| [commons](https://github.com/MeteoraAg/dlmm-pro-sdk/tree/main/commons "commons") | [commons](https://github.com/MeteoraAg/dlmm-pro-sdk/tree/main/commons "commons") | [chore: release 0.1.1](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/e1685638dc9286ea19037256482abe60d876b702 "chore: release 0.1.1") | last monthNov 12, 2026 |
| [src](https://github.com/MeteoraAg/dlmm-pro-sdk/tree/main/src "src") | [src](https://github.com/MeteoraAg/dlmm-pro-sdk/tree/main/src "src") | [fix: keep the sqrt price precision in tickPrice and tickUiPrice](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/f88cf6a2671616f282fc905f2a0c5a9e6fa4a477 "fix: keep the sqrt price precision in tickPrice and tickUiPrice  tickPrice squared the Q64.64 sqrt price as an integer and shifted the result back by 64 bits before converting it, which truncated the price to a multiple of 2^-64. Near MIN_TICK_ID that left about two significant digits, so neighbouring ticks printed the same price.  The sqrt price is converted to a Decimal first and squared there. The priceLower and priceUpper of the buildLiquidityShape columns use the same function.") | 2 weeks agoNov 24, 2026 |
| [tests](https://github.com/MeteoraAg/dlmm-pro-sdk/tree/main/tests "tests") | [tests](https://github.com/MeteoraAg/dlmm-pro-sdk/tree/main/tests "tests") | [fix: keep the sqrt price precision in tickPrice and tickUiPrice](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/f88cf6a2671616f282fc905f2a0c5a9e6fa4a477 "fix: keep the sqrt price precision in tickPrice and tickUiPrice  tickPrice squared the Q64.64 sqrt price as an integer and shifted the result back by 64 bits before converting it, which truncated the price to a multiple of 2^-64. Near MIN_TICK_ID that left about two significant digits, so neighbouring ticks printed the same price.  The sqrt price is converted to a Decimal first and squared there. The priceLower and priceUpper of the buildLiquidityShape columns use the same function.") | 2 weeks agoNov 24, 2026 |
| [.gitignore](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/.gitignore ".gitignore") | [.gitignore](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/.gitignore ".gitignore") | [feat(commons): Rust crate for quoting and reading DLMM Pro accounts](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/c54820859674ce50e6353dc3d01928226e9f1db4 "feat(commons): Rust crate for quoting and reading DLMM Pro accounts  dlmm-pro-commons builds the declare_program! types from the same IDL the TypeScript package ships and adds what integrators need off chain: PDAs, parsers for the accounts with a dynamic tail, quote_exact_in with tick_arrays_for_swap, Token-2022 transfer-fee and transfer-hook helpers, and claimable fee and reward previews. src/math is the program's math verbatim, without the msg! logging.  Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>") | 2 months agoOct 28, 2026 |
| [.prettierignore](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/.prettierignore ".prettierignore") | [.prettierignore](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/.prettierignore ".prettierignore") | [feat(commons): Rust crate for quoting and reading DLMM Pro accounts](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/c54820859674ce50e6353dc3d01928226e9f1db4 "feat(commons): Rust crate for quoting and reading DLMM Pro accounts  dlmm-pro-commons builds the declare_program! types from the same IDL the TypeScript package ships and adds what integrators need off chain: PDAs, parsers for the accounts with a dynamic tail, quote_exact_in with tick_arrays_for_swap, Token-2022 transfer-fee and transfer-hook helpers, and claimable fee and reward previews. src/math is the program's math verbatim, without the msg! logging.  Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>") | 2 months agoOct 28, 2026 |
| [CHANGELOG.md](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/CHANGELOG.md "CHANGELOG.md") | [CHANGELOG.md](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/CHANGELOG.md "CHANGELOG.md") | [chore: release 0.1.4](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/56d852b5a396d8f001e82901824064d1394e9931 "chore: release 0.1.4") | 2 weeks agoNov 24, 2026 |
| [Cargo.lock](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/Cargo.lock "Cargo.lock") | [Cargo.lock](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/Cargo.lock "Cargo.lock") | [chore: release 0.1.1](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/e1685638dc9286ea19037256482abe60d876b702 "chore: release 0.1.1") | last monthNov 12, 2026 |
| [Cargo.toml](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/Cargo.toml "Cargo.toml") | [Cargo.toml](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/Cargo.toml "Cargo.toml") | [feat(commons): Rust crate for quoting and reading DLMM Pro accounts](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/c54820859674ce50e6353dc3d01928226e9f1db4 "feat(commons): Rust crate for quoting and reading DLMM Pro accounts  dlmm-pro-commons builds the declare_program! types from the same IDL the TypeScript package ships and adds what integrators need off chain: PDAs, parsers for the accounts with a dynamic tail, quote_exact_in with tick_arrays_for_swap, Token-2022 transfer-fee and transfer-hook helpers, and claimable fee and reward previews. src/math is the program's math verbatim, without the msg! logging.  Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>") | 2 months agoOct 28, 2026 |
| [LICENSE](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/LICENSE "LICENSE") | [LICENSE](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/LICENSE "LICENSE") | [docs: README, function reference, changelog, and MIT license](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/095d593b4e26f3f9d190819adf4995c53fa7df3c "docs: README, function reference, changelog, and MIT license  Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>") | 2 months agoOct 15, 2026 |
| [README.md](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/README.md "README.md") | [README.md](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/README.md "README.md") | [test: restore pnpm test:charts for the strategy shapes](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/58d93a2313b93b4e663a0c990e4768693130806c "test: restore pnpm test:charts for the strategy shapes  Prints the column weights of the shapes built in the strategy tests as bar charts when DLMM_CHARTS=1, now including Wave. A small helper draws them, in place of the babar dependency the pre-release tree used. The script pins the default reporter because vitest hides the output of passing tests when it detects an agent.") | last monthNov 15, 2026 |
| [deny.toml](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/deny.toml "deny.toml") | [deny.toml](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/deny.toml "deny.toml") | [ci: add package audit checks](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/4c66c45cf03d002012b80973e830d4b505bd9108 "ci: add package audit checks") | last monthNov 3, 2026 |
| [docs.md](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/docs.md "docs.md") | [docs.md](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/docs.md "docs.md") | [docs: describe Wave as Spot near the price and BidAsk at the edges](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/b646c529011b23035511cbbbab3ae30ebb197426 "docs: describe Wave as Spot near the price and BidAsk at the edges") | last monthNov 14, 2026 |
| [package.json](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/package.json "package.json") | [package.json](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/package.json "package.json") | [chore: release 0.1.4](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/56d852b5a396d8f001e82901824064d1394e9931 "chore: release 0.1.4") | 2 weeks agoNov 24, 2026 |
| [pnpm-lock.yaml](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/pnpm-lock.yaml "pnpm-lock.yaml") | [pnpm-lock.yaml](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/pnpm-lock.yaml "pnpm-lock.yaml") | [ci: add package audit checks](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/4c66c45cf03d002012b80973e830d4b505bd9108 "ci: add package audit checks") | last monthNov 3, 2026 |
| [pnpm-workspace.yaml](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/pnpm-workspace.yaml "pnpm-workspace.yaml") | [pnpm-workspace.yaml](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/pnpm-workspace.yaml "pnpm-workspace.yaml") | [chore: drop comments that restate the code around them](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/9fb43193cf54c9adafadecfcf3110c5e0174df99 "chore: drop comments that restate the code around them") | last monthNov 11, 2026 |
| [rust-toolchain.toml](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/rust-toolchain.toml "rust-toolchain.toml") | [rust-toolchain.toml](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/rust-toolchain.toml "rust-toolchain.toml") | [feat(commons): Rust crate for quoting and reading DLMM Pro accounts](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/c54820859674ce50e6353dc3d01928226e9f1db4 "feat(commons): Rust crate for quoting and reading DLMM Pro accounts  dlmm-pro-commons builds the declare_program! types from the same IDL the TypeScript package ships and adds what integrators need off chain: PDAs, parsers for the accounts with a dynamic tail, quote_exact_in with tick_arrays_for_swap, Token-2022 transfer-fee and transfer-hook helpers, and claimable fee and reward previews. src/math is the program's math verbatim, without the msg! logging.  Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>") | 2 months agoOct 28, 2026 |
| [tsconfig.build.json](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/tsconfig.build.json "tsconfig.build.json") | [tsconfig.build.json](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/tsconfig.build.json "tsconfig.build.json") | [feat: program model for dlmm-pro 0.1.0](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/d86d5ae7828f821d7b6255c67d36bb0ea611eb50 "feat: program model for dlmm-pro 0.1.0  Replaces the pre-release client with the 0.1.0 model: the dlmm-pro and access-registry IDLs, program constants, PoolError with the IDL's codes, account types and decoders, PDAs, tick and liquidity math, base-fee and activation encoding, and Token-2022 transfer-hook resolution. The client services follow in a later commit.  Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>") | 2 months agoOct 15, 2026 |
| [tsconfig.json](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/tsconfig.json "tsconfig.json") | [tsconfig.json](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/tsconfig.json "tsconfig.json") | [fix: keep relative limit-order tick arrays within the tick range](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/393f494a1f6000cb346ce5f1ae0b83dd8903e4d3 "fix: keep relative limit-order tick arrays within the tick range  orderTickArrayIndexes clamps a relative band to the usable tick ids before deriving tick arrays, so a band edge past MAX_TICK_ID no longer adds the account of a tick array that cannot exist. Tests cover that edge and the initial sqrt price bounds of a static-config pool; the LiteSVM helper reads both program binaries the same way, and tsc now rejects unused locals and parameters.  Co-Authored-By: Claude Fable 5.1 <noreply@anthropic.com>") | 2 months agoOct 20, 2026 |
| [tsconfig.tests.json](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/tsconfig.tests.json "tsconfig.tests.json") | [tsconfig.tests.json](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/tsconfig.tests.json "tsconfig.tests.json") | [feat: program model for dlmm-pro 0.1.0](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/d86d5ae7828f821d7b6255c67d36bb0ea611eb50 "feat: program model for dlmm-pro 0.1.0  Replaces the pre-release client with the 0.1.0 model: the dlmm-pro and access-registry IDLs, program constants, PoolError with the IDL's codes, account types and decoders, PDAs, tick and liquidity math, base-fee and activation encoding, and Token-2022 transfer-hook resolution. The client services follow in a later commit.  Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>") | 2 months agoOct 15, 2026 |
| [vitest.config.ts](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/vitest.config.ts "vitest.config.ts") | [vitest.config.ts](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/vitest.config.ts "vitest.config.ts") | [feat: program model for dlmm-pro 0.1.0](https://github.com/MeteoraAg/dlmm-pro-sdk/commit/d86d5ae7828f821d7b6255c67d36bb0ea611eb50 "feat: program model for dlmm-pro 0.1.0  Replaces the pre-release client with the 0.1.0 model: the dlmm-pro and access-registry IDLs, program constants, PoolError with the IDL's codes, account types and decoders, PDAs, tick and liquidity math, base-fee and activation encoding, and Token-2022 transfer-hook resolution. The client services follow in a later commit.  Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>") | 2 months agoOct 15, 2026 |
| View all files |

## Repository files navigation

# DLMM Pro SDK

[Permalink: DLMM Pro SDK](https://github.com/MeteoraAg/dlmm-pro-sdk#dlmm-pro-sdk)

TypeScript SDK and Rust crate for the Meteora DLMM Pro program.

The function reference is in [docs.md](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/docs.md).

## Installation

[Permalink: Installation](https://github.com/MeteoraAg/dlmm-pro-sdk#installation)

```
pnpm add @meteora-ag/dlmm-pro-sdk
# or
npm install @meteora-ag/dlmm-pro-sdk
```

## Client

[Permalink: Client](https://github.com/MeteoraAg/dlmm-pro-sdk#client)

```
import { Connection } from "@solana/web3.js";
import { DlmmProClient } from "@meteora-ag/dlmm-pro-sdk";

const connection = new Connection("https://api.mainnet-beta.solana.com");
const client = new DlmmProClient(connection); // commitment "confirmed"
```

`client.pool`, `client.position`, `client.limitOrder`, and `client.reward`
build unsigned transactions with the fee payer set; `client.state` reads accounts. Builders resolve Token-2022
transfer-hook accounts and the pool's bitmap extension when you omit them,
and the limit-order builders derive their tick arrays. User token accounts
default to associated token accounts, created when missing, and native SOL is
wrapped and unwrapped in the same transaction.

## Swap

[Permalink: Swap](https://github.com/MeteoraAg/dlmm-pro-sdk#swap)

```
const poolState = await client.state.fetchPool(pool);
const inputAmount = new BN(1_000_000);
const { quote, tickArrays, tickArrayBitmapExtension } =
  await client.pool.quoteExactIn({
    pool,
    inputAmount,
    swapForY: true, // sell X for Y
    swapper: user.publicKey,
  });
if (!quote.amountLeft.isZero()) {
  throw new Error("Not enough liquidity for this input");
}

const { tx } = await client.pool.swap({
  pool,
  tokenXMint: poolState.tokenXMint,
  tokenYMint: poolState.tokenYMint,
  user: user.publicKey,
  swapForY: true,
  tickArrays,
  tickArrayBitmapExtension,
  parameters: {
    inputAmount,
    minimumOutputAmount: quote.transferFeeExcludedOutAmount
      .muln(9_950)
      .divn(10_000), // 0.5% slippage
  },
});
await sendAndConfirmTransaction(connection, tx, [user]);
```

## Open a position and add liquidity

[Permalink: Open a position and add liquidity](https://github.com/MeteoraAg/dlmm-pro-sdk#open-a-position-and-add-liquidity)

```
const { tickSpacing, tickCurrentId, sqrtPrice } = poolState;
const aligned = Math.floor(tickCurrentId / tickSpacing) * tickSpacing;
const tickRanges = [\
  {\
    tickLowerId: aligned - 10 * tickSpacing,\
    tickUpperId: aligned + 10 * tickSpacing,\
  },\
];

const nft = Keypair.generate();
const opened = await client.position.openPosition({
  pool,
  owner: owner.publicKey,
  payer: owner.publicKey,
  nftMint: nft.publicKey,
  tickRanges,
});
await sendAndConfirmTransaction(connection, opened.tx, [owner, nft]);

const maxAmountX = new BN(1_000_000);
const maxAmountY = new BN(1_000_000);
const liquidity = getLiquidityFromAmounts({
  maxTokenX: maxAmountX,
  maxTokenY: maxAmountY,
  tickLowerId: tickRanges[0].tickLowerId,
  tickUpperId: tickRanges[0].tickUpperId,
  tickCurrentId,
  currentSqrtPrice: sqrtPrice,
});
const added = await client.position.addLiquidity({
  pool,
  nftMint: nft.publicKey,
  owner: owner.publicKey,
  signer: owner.publicKey,
  tokenXMint: poolState.tokenXMint,
  tokenYMint: poolState.tokenYMint,
  tickRanges,
  parameters: {
    maxAmountX,
    maxAmountY,
    expectedLayoutVersion: null,
    bitmap: liquidityBitmap([0]), // slot 0
    liquidities: [liquidity],
  },
});
await sendAndConfirmTransaction(connection, added.tx, [owner]);
```

`buildLiquidityShape`, `multiplierFromAmounts`, and `addLiquidityByWeight`
spread a deposit over many ranges with a Spot, Curve, BidAsk, Wave, or
custom profile; see [docs.md](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/docs.md#liquidity-shape-functions).

## Claim fees

[Permalink: Claim fees](https://github.com/MeteoraAg/dlmm-pro-sdk#claim-fees)

```
const claimable = await client.position.getClaimableFees({
  pool,
  nftMint: nft.publicKey,
});
const { tx } = await client.position.claimFee({
  pool,
  nftMint: nft.publicKey,
  owner: owner.publicKey,
  signer: owner.publicKey,
  tokenXMint: poolState.tokenXMint,
  tokenYMint: poolState.tokenYMint,
  bitmap: claimable.bitmap,
  tickRanges: claimable.tickRanges,
});
await sendAndConfirmTransaction(connection, tx, [owner]);
```

## Rust

[Permalink: Rust](https://github.com/MeteoraAg/dlmm-pro-sdk#rust)

`dlmm-pro-commons` in [commons/](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/commons) is for Rust integrators such as
aggregators. It is not on crates.io; depend on it from git:

```
[dependencies]
dlmm-pro-commons = { git = "https://github.com/MeteoraAg/dlmm-pro-sdk" }
```

It provides the `declare_program!(dlmm_pro)` types and instruction structs,
PDAs and constants, parsers for the accounts with a dynamic tail
(`DynamicPool`, `DynamicTickArray`, `DynamicOracle`, `DynamicLimitOrder`,
`DynamicPositionArray`), `quote_exact_in` with `tick_arrays_for_swap`,
Token-2022 transfer-fee and transfer-hook helpers, and `claimable_fees` and
`claimable_rewards`. `AccountDeserialize` on the `declare_program!` account
types panics on accounts with a dynamic tail; use the `Dynamic*` parsers.

```
use dlmm_pro_commons::*;

let pool_state = DynamicPool::deserialize(&pool_account_data)?;
// The account at derive_tick_array_bitmap_extension(pool), once the pool has one.
let extension = if pool_state.pool.is_bitmap_extension_initialized() {
    Some(deserialize_anchor_pod_account::<TickArrayBitmapExtension>(&extension_account_data)?)
} else {
    None
};
let tick_arrays =
    tick_arrays_for_swap(pool, &pool_state.pool, extension.as_ref(), swap_for_y, 3)?;
// Fetch and parse the tick arrays and both mints, then:
let quote = quote_exact_in(QuoteExactInParams { /* pool address, parsed accounts, mint data, clock */ })?;
```

## Program addresses

[Permalink: Program addresses](https://github.com/MeteoraAg/dlmm-pro-sdk#program-addresses)

- DLMM Pro: `dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n`
- Access registry: `regUFehW9oycnaV2auYyfqyYjKG1W1uLNT7rtUeemQr`

The IDLs are exported as `DlmmProIDL` and `AccessRegistryIDL`, and as JSON
from `@meteora-ag/dlmm-pro-sdk/idl/dlmm-pro` and
`@meteora-ag/dlmm-pro-sdk/idl/access-registry`.

## Development

[Permalink: Development](https://github.com/MeteoraAg/dlmm-pro-sdk#development)

Node 22 and pnpm; Rust per `rust-toolchain.toml`. Both test suites run
against committed program binaries in LiteSVM.

```
pnpm install
pnpm format     # prettier --check
pnpm typecheck
pnpm test
pnpm test:charts # charts the liquidity shapes in the strategy tests
pnpm build

cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

## License

[Permalink: License](https://github.com/MeteoraAg/dlmm-pro-sdk#license)

This SDK is released under the [MIT License](https://github.com/MeteoraAg/dlmm-pro-sdk/blob/main/LICENSE). The on-chain DLMM
Pro program is not covered by this license.

## About

A Typescript SDK and Rust Commons Library for building tick-based concentrated liquidity positions on Meteora's DLMM Pro

### Topics

[meteora](https://github.com/topics/meteora) [meteora-dlmm-pro](https://github.com/topics/meteora-dlmm-pro)

### Resources

[Readme](https://github.com/MeteoraAg/dlmm-pro-sdk#readme-ov-file)

[MIT license](https://github.com/MeteoraAg/dlmm-pro-sdk#MIT-1-ov-file)

[Activity](https://github.com/MeteoraAg/dlmm-pro-sdk/activity)

[Custom properties](https://github.com/MeteoraAg/dlmm-pro-sdk/custom-properties)

### Stars

**2** stars

### Watchers

**0** watching

### Forks

[**0** forks](https://github.com/MeteoraAg/dlmm-pro-sdk/forks)

[Report repository](https://github.com/contact/report-content?content_url=https%3A%2F%2Fgithub.com%2FMeteoraAg%2Fdlmm-pro-sdk&report=MeteoraAg+%28user%29)

## [Releases](https://github.com/MeteoraAg/dlmm-pro-sdk/releases)

No releases published

## [Contributors](https://github.com/MeteoraAg/dlmm-pro-sdk/graphs/contributors) 1 (1)

- [![@dannxbt](https://avatars.githubusercontent.com/u/42776950?s=64&v=4)](https://github.com/dannxbt) [**dannxbt** dann](https://github.com/dannxbt)

## Languages

- [TypeScript74.9%](https://github.com/MeteoraAg/dlmm-pro-sdk/search?l=typescript)
- [Rust25.1%](https://github.com/MeteoraAg/dlmm-pro-sdk/search?l=rust)

You can’t perform that action at this time.
