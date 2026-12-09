# Code blocks: typescript-getting-started

- **Source:** https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/getting-started.md
- **Fetched:** 2026-12-08
- **Blocks:** 9

Narrative and tables: open the source URL. KB math: `02`–`04` in parent directory.

## Block 1 (`bash theme={"system"}`)

```bash theme={"system"}
> npm install @meteora-ag/dlmm @solana/web3.js
> 
```

## Block 2 (`bash theme={"system"}`)

```bash theme={"system"}
> pnpm install @meteora-ag/dlmm @solana/web3.js
> 
```

## Block 3 (`bash theme={"system"}`)

```bash theme={"system"}
> yarn add @meteora-ag/dlmm @solana/web3.js
> 
```

## Block 4 (`typescript theme={"system"}`)

```typescript theme={"system"}
import DLMM from "@meteora-ag/dlmm";
import { Connection, PublicKey } from "@solana/web3.js";
import BN from "bn.js";

const connection = new Connection(process.env.RPC_URL!, "confirmed");

const poolAddress = new PublicKey("ARwi1S4DaiTG5DX7S4M4ZsrXqpMD1MrTmbu9ue2tpmEq");
const dlmmPool = await DLMM.create(connection, poolAddress, {
  cluster: "mainnet-beta",
});
```

## Block 5 (`bash theme={"system"}`)

```bash theme={"system"}
curl "https://dlmm.datapi.meteora.ag/pools?page=1&page_size=20"
```

## Block 6 (`typescript theme={"system"}`)

```typescript theme={"system"}
const pools = await DLMM.createMultiple(connection, [
  poolAddress,
  ...otherPoolAddresses,
]);
```

## Block 7 (`typescript theme={"system"}`)

```typescript theme={"system"}
LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo
```

## Block 8 (`typescript theme={"system"}`)

```typescript theme={"system"}
const dlmmPool = await DLMM.create(connection, poolAddress, {
  cluster: "devnet",
})
```

## Block 9 (`bash theme={"system"}`)

```bash theme={"system"}
cd ts-client
pnpm install
pnpm run build
pnpm run unit-test
```
