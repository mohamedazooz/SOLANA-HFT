const { Connection, PublicKey, SYSVAR_CLOCK_PUBKEY } = require("@solana/web3.js");
const { Raydium, PoolUtils } = require("@raydium-io/raydium-sdk-v2");
const BN = require("bn.js");
const Decimal = require("decimal.js");

const endpoint = process.env.DEVNET_RPC_HTTP_URL || "https://api.devnet.solana.com";
const poolId = process.env.RAYDIUM_EXTENSION_POOL_ID || "dRZ7Qtgtd73KGEfiUxuW2Zgy7fMbR4aD9wnvG6ainuE";
const multipliers = (process.env.RAYDIUM_EXTENSION_WHOLE_TOKEN_AMOUNTS || "1,10,100,1000,10000")
  .split(",").map((value) => Number(value)).filter((value) => Number.isSafeInteger(value) && value > 0);

function countBits(bytes) {
  let count = 0;
  for (const byte of bytes) {
    let value = byte;
    while (value) {
      value &= value - 1;
      count += 1;
    }
  }
  return count;
}

(async () => {
  const connection = new Connection(endpoint, "confirmed");
  const raydium = await Raydium.load({
    connection,
    owner: undefined,
    cluster: "devnet",
    disableFeatureCheck: true,
    disableLoadToken: true,
  });
  const epochInfo = await raydium.fetchEpochInfo();
  const clock = await connection.getAccountInfo(SYSVAR_CLOCK_PUBKEY, "confirmed");
  if (!clock) throw new Error("Devnet Clock sysvar missing");
  const blockTimestamp = Number(clock.data.readBigInt64LE(32));
  const pool = new PublicKey(poolId);
  const { poolInfo, computePoolInfo, tickData } = await raydium.clmm.getPoolInfoFromRpc(poolId);
  const [extensionPda] = PublicKey.findProgramAddressSync(
    [Buffer.from("pool_tick_array_bitmap_extension"), pool.toBuffer()],
    computePoolInfo.programId,
  );
  const extensionAccount = await connection.getAccountInfo(extensionPda, "confirmed");
  if (!extensionAccount) throw new Error("TickArrayBitmapExtension account missing");
  if (!extensionAccount.owner.equals(computePoolInfo.programId)) {
    throw new Error("TickArrayBitmapExtension owner mismatch");
  }
  if (extensionAccount.data.length !== 1832) {
    throw new Error("TickArrayBitmapExtension size mismatch: " + extensionAccount.data.length);
  }
  const positive = extensionAccount.data.subarray(40, 936);
  const negative = extensionAccount.data.subarray(936, 1832);
  const tickSpacing = Number(computePoolInfo.tickSpacing);
  const tickCurrent = Number(computePoolInfo.tickCurrent);
  const boundary = 512 * 60 * tickSpacing;
  const tickArrayStartByAddress = new Map(
    Object.values(tickData[poolId] || {}).map((entry) => [
      entry.address.toBase58(),
      entry.startTickIndex,
    ]),
  );
  const directions = [
    { name: "A_TO_B", input: poolInfo.mintA },
    { name: "B_TO_A", input: poolInfo.mintB },
  ];
  const results = [];
  for (const direction of directions) {
    for (const wholeTokens of multipliers) {
      const amountIn = new BN(10).pow(new BN(direction.input.decimals)).muln(wholeTokens);
      try {
        const quote = PoolUtils.computeAmountOut({
          poolInfo: computePoolInfo,
          tickarrayBitmapExtension: computePoolInfo.exBitmapInfo,
          tickArrayCache: tickData[poolId],
          baseMint: new PublicKey(direction.input.address),
          amountIn,
          slippage: 0,
          epochInfo,
          catchLiquidityInsufficient: false,
          blockTimestamp,
          priceLimit: new Decimal(0),
        });
        const traversed = quote.remainingAccounts.map((key) => ({
          address: key.toBase58(),
          startTickIndex: tickArrayStartByAddress.get(key.toBase58()) ?? null,
        }));
        const extensionArrays = traversed.filter((item) =>
          item.startTickIndex !== null
          && (item.startTickIndex <= -boundary || item.startTickIndex >= boundary),
        );
        results.push({
          direction: direction.name,
          wholeTokens,
          amountInRaw: amountIn.toString(),
          amountOutRaw: quote.amountOut.amount.toString(),
          feeRaw: quote.fee.toString(),
          allTrade: quote.allTrade,
          traversed,
          extensionArrays,
          crossedExtensionBoundary: extensionArrays.length > 0,
        });
      } catch (error) {
        results.push({
          direction: direction.name,
          wholeTokens,
          amountInRaw: amountIn.toString(),
          error: String(error.message || error),
        });
      }
    }
  }
  process.stdout.write(JSON.stringify({
    cluster: "devnet",
    poolId,
    slotHint: null,
    tickCurrent,
    tickSpacing,
    defaultBitmapBoundary: boundary,
    extensionPda: extensionPda.toBase58(),
    extensionOwner: extensionAccount.owner.toBase58(),
    extensionDataLength: extensionAccount.data.length,
    positiveInitializedBits: countBits(positive),
    negativeInitializedBits: countBits(negative),
    sdkTickArraysLoaded: tickArrayStartByAddress.size,
    results,
  }, null, 2) + "\n");
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
