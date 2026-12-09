# Code blocks: typescript-examples

- **Source:** https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/examples.md
- **Fetched:** 2026-12-08
- **Blocks:** 11

Narrative and tables: open the source URL. KB math: `02`–`04` in parent directory.

## Block 1 (`typescript theme={"system"}`)

```typescript theme={"system"}
import DLMM, { StrategyType } from "@meteora-ag/dlmm";
import { Connection, Keypair, PublicKey, sendAndConfirmTransaction } from "@solana/web3.js";
import BN from "bn.js";

const connection = new Connection(process.env.RPC_URL!, "confirmed");
const user = Keypair.fromSecretKey(/* your signer bytes */);
const lbPair = new PublicKey("...");

const pool = await DLMM.create(connection, lbPair, {
  cluster: "mainnet-beta",
});
```

## Block 2 (`typescript theme={"system"}`)

```typescript theme={"system"}
const swapYtoX = true;
const inAmount = new BN(5_000_000);
const slippageBps = new BN(50);

const binArrays = await pool.getBinArrayForSwap(swapYtoX, 4);
const quote = pool.swapQuote(
  inAmount,
  swapYtoX,
  slippageBps,
  binArrays,
  false,
);

const [inToken, outToken] = swapYtoX
  ? [pool.tokenY.mint.address, pool.tokenX.mint.address]
  : [pool.tokenX.mint.address, pool.tokenY.mint.address];

const tx = await pool.swap({
  inToken,
  outToken,
  inAmount: quote.consumedInAmount,
  minOutAmount: quote.minOutAmount,
  lbPair: pool.pubkey,
  user: user.publicKey,
  binArraysPubkey: quote.binArraysPubkey,
});

const signature = await sendAndConfirmTransaction(connection, tx, [user]);
```

## Block 3 (`typescript theme={"system"}`)

```typescript theme={"system"}
const activeBin = await pool.getActiveBin();
const position = Keypair.generate();

const minBinId = activeBin.binId - 10;
const maxBinId = activeBin.binId + 10;

const tx = await pool.initializePositionAndAddLiquidityByStrategy({
  positionPubKey: position.publicKey,
  user: user.publicKey,
  totalXAmount: new BN(1_000_000),
  totalYAmount: new BN(1_000_000),
  strategy: {
    minBinId,
    maxBinId,
    strategyType: StrategyType.Spot,
  },
});

const signature = await sendAndConfirmTransaction(connection, tx, [
  user,
  position,
]);
```

## Block 4 (`typescript theme={"system"}`)

```typescript theme={"system"}
const tx = await pool.addLiquidityByStrategy({
  positionPubKey: position.publicKey,
  user: user.publicKey,
  totalXAmount: new BN(500_000),
  totalYAmount: new BN(500_000),
  strategy: {
    minBinId,
    maxBinId,
    strategyType: StrategyType.Spot,
  },
});

await sendAndConfirmTransaction(connection, tx, [user]);
```

## Block 5 (`typescript theme={"system"}`)

```typescript theme={"system"}
const { userPositions } = await pool.getPositionsByUserAndLbPair(
  user.publicKey,
);

for (const position of userPositions) {
  console.log(position.publicKey.toBase58());
  console.log(position.positionData.lowerBinId);
  console.log(position.positionData.upperBinId);
}
```

## Block 6 (`typescript theme={"system"}`)

```typescript theme={"system"}
const txs = await pool.removeLiquidity({
  position: position.publicKey,
  user: user.publicKey,
  fromBinId: minBinId,
  toBinId: maxBinId,
  bps: new BN(10_000),
  shouldClaimAndClose: true,
});

for (const tx of txs) {
  await sendAndConfirmTransaction(connection, tx, [user]);
}
```

## Block 7 (`typescript theme={"system"}`)

```typescript theme={"system"}
const txs = await pool.claimAllRewardsByPosition({
  owner: user.publicKey,
  position: position.publicKey,
});

for (const tx of txs) {
  await sendAndConfirmTransaction(connection, tx, [user]);
}
```

## Block 8 (`typescript theme={"system"}`)

```typescript theme={"system"}
const limitOrder = Keypair.generate();
await pool.refetchStates();

const activeId = pool.lbPair.activeId;
const isAskSide = true;
const binIds = [activeId + 1, activeId + 20];
const amountPerBin = new BN(1_000_000);

const tx = await pool.placeLimitOrder({
  owner: user.publicKey,
  sender: user.publicKey,
  payer: user.publicKey,
  limitOrder: limitOrder.publicKey,
  params: {
    isAskSide,
    relativeBin: null,
    bins: binIds.map((id) => ({ id, amount: amountPerBin })),
  },
});

await sendAndConfirmTransaction(connection, tx, [user, limitOrder]);
```

## Block 9 (`typescript theme={"system"}`)

```typescript theme={"system"}
const { bins } = await pool.getBinsBetweenLowerAndUpperBound(
  Math.min(...binIds),
  Math.max(...binIds),
);
```

## Block 10 (`typescript theme={"system"}`)

```typescript theme={"system"}
const { limitOrderData } = await pool.getLimitOrder(limitOrder.publicKey);
const binIdsToCancel = limitOrderData.limitOrderBinData
  .filter((bin) => !bin.empty)
  .map((bin) => bin.binId);

const cancelTx = await pool.cancelLimitOrder({
  limitOrderPubkey: limitOrder.publicKey,
  owner: user.publicKey,
  rentReceiver: user.publicKey,
  binIds: binIdsToCancel,
});

await sendAndConfirmTransaction(connection, cancelTx, [user]);
```

## Block 11 (`typescript theme={"system"}`)

```typescript theme={"system"}
import { NATIVE_MINT } from "@solana/spl-token";
import DLMM from "@meteora-ag/dlmm";
import { PublicKey, sendAndConfirmTransaction } from "@solana/web3.js";
import BN from "bn.js";

const tokenX = new PublicKey("...");
const tokenY = NATIVE_MINT;
const presetParameter2 = new PublicKey("...");

const presetState = await DLMM.getAllPresetParameters(connection, {
  cluster: "devnet",
});

const binStep = presetState.presetParameter2.find((preset) =>
  preset.publicKey.equals(presetParameter2),
)?.account.binStep;

if (!binStep) {
  throw new Error("PresetParameter2 not found");
}

const activeId = new BN(DLMM.getBinIdFromPrice(0.000008, binStep, true));

const tx = await DLMM.createLbPair2(
  connection,
  user.publicKey,
  tokenX,
  tokenY,
  presetParameter2,
  activeId,
  { cluster: "devnet" },
);

await sendAndConfirmTransaction(connection, tx, [user]);
```
