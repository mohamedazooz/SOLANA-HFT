# Code blocks: typescript-sdk-reference

- **Source:** https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/reference.md
- **Fetched:** 2026-12-08
- **Blocks:** 17

Narrative and tables: open the source URL. KB math: `02`–`04` in parent directory.

## Block 1 (`typescript theme={"system"}`)

```typescript theme={"system"}
import DLMM, {
  ActivationType,
  CollectFeeMode,
  ConcreteFunctionType,
  PairType,
  ResizeSide,
  StrategyType,
  deriveBinArray,
  getBinArrayIndexesCoverage,
} from "@meteora-ag/dlmm"
```

## Block 2 (`typescript theme={"system"}`)

```typescript theme={"system"}
LBCLMM_PROGRAM_IDS = {
  devnet: "LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo",
  localhost: "LbVRzDTvBDEcrthxfZ4RL6yiq3uZw8bS6MwtdY6UhFQ",
  "mainnet-beta": "LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo",
}
```

## Block 3 (`typescript theme={"system"}`)

```typescript theme={"system"}
type Opt = {
  cluster?: Cluster | "localhost"
  programId?: PublicKey
  skipSolWrappingOperation?: boolean
}
```

## Block 4 (`typescript theme={"system"}`)

```typescript theme={"system"}
interface StrategyParameters {
  maxBinId: number
  minBinId: number
  strategyType: StrategyType
  singleSidedX?: boolean
}
```

## Block 5 (`typescript theme={"system"}`)

```typescript theme={"system"}
static create(
  connection: Connection,
  dlmm: PublicKey,
  opt?: Opt,
): Promise<DLMM>
```

## Block 6 (`typescript theme={"system"}`)

```typescript theme={"system"}
const pool = await DLMM.create(connection, poolAddress, {
  cluster: "mainnet-beta",
})
```

## Block 7 (`typescript theme={"system"}`)

```typescript theme={"system"}
static createMultiple(
  connection: Connection,
  dlmmList: PublicKey[],
  opt?: Opt,
): Promise<DLMM[]>
```

## Block 8 (`typescript theme={"system"}`)

```typescript theme={"system"}
type GetPositionsOpt = {
  chunkSize?: number
  onChunkFetched?: ChunkCallback
  isParallelExecution?: boolean
}
```

## Block 9 (`typescript theme={"system"}`)

```typescript theme={"system"}
static createLbPair2(
  connection: Connection,
  funder: PublicKey,
  tokenX: PublicKey,
  tokenY: PublicKey,
  presetParameter: PublicKey,
  activeId: BN,
  opt?: Opt,
): Promise<Transaction>
```

## Block 10 (`typescript theme={"system"}`)

```typescript theme={"system"}
static createCustomizablePermissionlessLbPair2(
  connection: Connection,
  binStep: BN,
  tokenX: PublicKey,
  tokenY: PublicKey,
  activeId: BN,
  feeBps: BN,
  activationType: ActivationType,
  hasAlphaVault: boolean,
  creatorKey: PublicKey,
  activationPoint?: BN,
  creatorPoolOnOffControl?: boolean,
  concreteFunctionType?: ConcreteFunctionType,
  collectFeeMode?: CollectFeeMode,
  opt?: Opt,
): Promise<Transaction>
```

## Block 11 (`typescript theme={"system"}`)

```typescript theme={"system"}
const activeBin = await pool.getActiveBin()
const price = pool.fromPricePerLamport(Number(activeBin.price))
const binId = pool.getBinIdFromPrice(Number(price), true)
```

## Block 12 (`typescript theme={"system"}`)

```typescript theme={"system"}
type TInitializePositionAndAddLiquidityParamsByStrategy = {
  positionPubKey: PublicKey
  totalXAmount: BN
  totalYAmount: BN
  strategy: StrategyParameters
  user: PublicKey
  slippage?: number
}
```

## Block 13 (`typescript theme={"system"}`)

```typescript theme={"system"}
type TInitializePositionAndAddLiquidityParams = {
  positionPubKey: PublicKey
  totalXAmount: BN
  totalYAmount: BN
  xYAmountDistribution: BinAndAmount[]
  user: PublicKey
  slippage?: number
}
```

## Block 14 (`typescript theme={"system"}`)

```typescript theme={"system"}
removeLiquidity({
  user,
  position,
  fromBinId,
  toBinId,
  bps,
  shouldClaimAndClose = false,
  skipUnwrapSOL = false,
}): Promise<Transaction[]>
```

## Block 15 (`typescript theme={"system"}`)

```typescript theme={"system"}
const binArrays = await pool.getBinArrayForSwap(true)
const quote = pool.swapQuote(new BN(1_000_000), true, new BN(50), binArrays)

const tx = await pool.swap({
  inToken: pool.tokenX.publicKey,
  outToken: pool.tokenY.publicKey,
  inAmount: quote.consumedInAmount,
  minOutAmount: quote.minOutAmount,
  lbPair: pool.pubkey,
  user: wallet.publicKey,
  binArraysPubkey: quote.binArraysPubkey,
})
```

## Block 16 (`typescript theme={"system"}`)

```typescript theme={"system"}
{
  initBinArrayInstructions: TransactionInstruction[]
  rebalancePositionInstruction: TransactionInstruction[]
}
```

## Block 17 (`typescript theme={"system"}`)

```typescript theme={"system"}
getPotentialToken2022IxDataAndAccounts(actionType, rewardIndex?)
```
