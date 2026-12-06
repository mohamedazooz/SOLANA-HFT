const { Connection, PublicKey, SYSVAR_CLOCK_PUBKEY } = require("@solana/web3.js");
const { Raydium, PoolUtils } = require("@raydium-io/raydium-sdk-v2");
const BN = require("bn.js");
const Decimal = require("decimal.js");

const endpoint = process.env.DEVNET_RPC_HTTP_URL || "https://api.devnet.solana.com";
const programId = new PublicKey("DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH");
const EXTENSION_SIZE = 1832;
const DEFAULT_BITMAP_ARRAYS = 512;
const TICKS_PER_ARRAY = 60;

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

  const extensionAccounts = await connection.getProgramAccounts(programId, {
    commitment: "confirmed",
    filters: [{ dataSize: EXTENSION_SIZE }],
  });
  const candidates = [];
  for (const item of extensionAccounts) {
    const data = item.account.data;
    if (data.length !== EXTENSION_SIZE) continue;
    const positive = data.subarray(40, 936);
    const negative = data.subarray(936, 1832);
    const positiveNonZero = positive.some((byte) => byte !== 0);
    const negativeNonZero = negative.some((byte) => byte !== 0);
    if (!positiveNonZero && !negativeNonZero) continue;
    candidates.push({
      poolId: new PublicKey(data.subarray(8, 40)),
      extension: item.pubkey,
      positiveNonZero,
      negativeNonZero,
    });
  }

  const poolIds = candidates.map((item) => item.poolId.toBase58());
  const rpcPoolInfo = await raydium.clmm.getRpcClmmPoolInfos({
    poolIds,
    config: { batchRequest: true, chunkCount: 100 },
  });
  for (const candidate of candidates) {
    const pool = rpcPoolInfo[candidate.poolId.toBase58()];
    if (!pool) continue;
    candidate.tickCurrent = Number(pool.tickCurrent);
    candidate.tickSpacing = Number(pool.tickSpacing);
    candidate.boundaryTick = DEFAULT_BITMAP_ARRAYS * TICKS_PER_ARRAY * candidate.tickSpacing;
    candidate.distanceToBoundary = Math.abs(Math.abs(candidate.tickCurrent) - candidate.boundaryTick);
  }
  const ranked = candidates
    .filter((item) => Number.isFinite(item.tickCurrent))
    .sort((a, b) => a.distanceToBoundary - b.distanceToBoundary);

  const hits = [];
  const checked = [];
  for (const candidate of ranked.slice(0, 40)) {
    const poolId = candidate.poolId.toBase58();
    let poolData;
    try {
      poolData = await raydium.clmm.getPoolInfoFromRpc(poolId);
    } catch (error) {
      checked.push({ poolId, error: String(error.message || error) });
      continue;
    }
    const { poolInfo, computePoolInfo, tickData } = poolData;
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
    const poolChecks = [];
    for (const direction of directions) {
      for (const wholeTokens of [1, 10, 100, 1000, 10000]) {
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
          const crossed = traversed.some((entry) =>
            entry.startTickIndex !== null
            && (entry.startTickIndex <= -candidate.boundaryTick
              || entry.startTickIndex >= candidate.boundaryTick),
          );
          const result = {
            direction: direction.name,
            amountInRaw: amountIn.toString(),
            amountOutRaw: quote.amountOut.amount.toString(),
            feeRaw: quote.fee.toString(),
            allTrade: quote.allTrade,
            remainingAccounts: traversed,
            crossedExtensionBoundary: crossed,
          };
          poolChecks.push(result);
          if (crossed) {
            hits.push({
              poolId,
              extension: candidate.extension.toBase58(),
              positiveBitmapNonEmpty: candidate.positiveNonZero,
              negativeBitmapNonEmpty: candidate.negativeNonZero,
              tickCurrent: candidate.tickCurrent,
              tickSpacing: candidate.tickSpacing,
              boundaryTick: candidate.boundaryTick,
              direction: direction.name,
              amountInRaw: amountIn.toString(),
              amountOutRaw: quote.amountOut.amount.toString(),
              feeRaw: quote.fee.toString(),
              traversed,
            });
          }
        } catch (error) {
          poolChecks.push({
            direction: direction.name,
            amountInRaw: amountIn.toString(),
            error: String(error.message || error),
          });
        }
      }
    }
    checked.push({
      poolId,
      extension: candidate.extension.toBase58(),
      tickCurrent: candidate.tickCurrent,
      tickSpacing: candidate.tickSpacing,
      boundaryTick: candidate.boundaryTick,
      distanceToBoundary: candidate.distanceToBoundary,
      positiveBitmapNonEmpty: candidate.positiveNonZero,
      negativeBitmapNonEmpty: candidate.negativeNonZero,
      poolChecks,
    });
    if (hits.length >= 3) break;
  }

  process.stdout.write(JSON.stringify({
    cluster: "devnet",
    programId: programId.toBase58(),
    extensionAccountsScanned: extensionAccounts.length,
    nonEmptyExtensionBitmaps: candidates.length,
    candidatesWithDecodedPools: ranked.length,
    checkedPools: checked.length,
    hits,
    checked,
  }, null, 2) + "\n");
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
