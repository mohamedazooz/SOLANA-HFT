const { createHash } = require("crypto");
const fs = require("fs");
const { Connection, PublicKey, SYSVAR_CLOCK_PUBKEY } = require("@solana/web3.js");
const { Raydium, PoolUtils } = require("@raydium-io/raydium-sdk-v2");
const BN = require("bn.js");
const Decimal = require("decimal.js");

const endpoint = process.env.DEVNET_RPC_HTTP_URL || "https://api.devnet.solana.com";
const snapshotPath = process.env.RAYDIUM_SHARED_SNAPSHOT;
if (!snapshotPath) throw new Error("RAYDIUM_SHARED_SNAPSHOT must point to the frozen Rust/SDK snapshot JSON");
const root = JSON.parse(fs.readFileSync(snapshotPath, "utf8"));
const digest = (data) => createHash("sha256").update(data).digest("hex");
const rawAmount = (decimals, numerator, denominator) =>
  new BN(10).pow(new BN(decimals)).muln(numerator).divn(denominator);

function installSnapshotRpc(connection, snapshot) {
  const methodNames = [
    "getMultipleAccountsInfo",
    "getMultipleAccountsInfoAndContext",
    "getAccountInfo",
    "getAccountInfoAndContext",
    "getSlot",
    "getProgramAccounts",
  ];
  const original = Object.fromEntries(methodNames.map((name) => [name, connection[name]]));
  const accounts = new Map(snapshot.accounts.map((item) => [item.pubkey, item]));
  const toAccountInfo = (pubkey) => {
    const key = pubkey.toBase58();
    const item = accounts.get(key);
    if (!item) throw new Error("immutable snapshot missing requested account " + key);
    return {
      data: Buffer.from(item.dataBase64, "base64"),
      executable: item.executable,
      lamports: item.lamports,
      owner: new PublicKey(item.owner),
      rentEpoch: item.rentEpoch,
    };
  };
  connection.getMultipleAccountsInfo = async (keys) => keys.map(toAccountInfo);
  connection.getMultipleAccountsInfoAndContext = async (keys) => ({
    context: { slot: snapshot.slot },
    value: keys.map(toAccountInfo),
  });
  connection.getAccountInfo = async (key) => toAccountInfo(key);
  connection.getAccountInfoAndContext = async (key) => ({
    context: { slot: snapshot.slot },
    value: toAccountInfo(key),
  });
  connection.getSlot = async () => snapshot.slot;
  connection.getProgramAccounts = async () => {
    throw new Error("getProgramAccounts is forbidden after immutable snapshot freeze");
  };
  return () => {
    for (const name of methodNames) connection[name] = original[name];
  };
}

function findNextInitializedTick(tickArrayCache, tickCurrent, tickSpacing, zeroForOne) {
  const candidates = [];
  for (const array of Object.values(tickArrayCache || {})) {
    for (let index = 0; index < (array.ticks || []).length; index += 1) {
      const gross = array.ticks[index].liquidityGross;
      if (!gross || new BN(gross.toString()).isZero()) continue;
      const tickIndex = array.startTickIndex + index * tickSpacing;
      if (zeroForOne ? tickIndex <= tickCurrent : tickIndex > tickCurrent) candidates.push(tickIndex);
    }
  }
  candidates.sort(zeroForOne ? (a, b) => b - a : (a, b) => a - b);
  return candidates.length ? candidates[0] : null;
}

(async () => {
  const out = {
    cluster: "devnet",
    sdk: "@raydium-io/raydium-sdk-v2",
    sdkVersion: require("@raydium-io/raydium-sdk-v2/package.json").version,
    snapshotMode: "read-only immutable snapshot; no RPC account reads after freeze",
    pools: [],
  };

  for (const poolEntry of root.pools || []) {
    const sharedSnapshot = poolEntry.sharedSnapshot;
    if (!sharedSnapshot || sharedSnapshot.format !== "solana-hft-raydium-snapshot-v1") {
      throw new Error("unsupported or missing shared snapshot for pool " + poolEntry.poolId);
    }
    const poolId = poolEntry.poolId;
    const connection = new Connection(endpoint, "confirmed");
    const restore = null;
    const raydium = await Raydium.load({
      connection,
      owner: undefined,
      cluster: "devnet",
      disableFeatureCheck: true,
      disableLoadToken: true,
    });
    const restoreSnapshot = installSnapshotRpc(connection, sharedSnapshot);
    const clockItem = sharedSnapshot.accounts.find((item) => item.pubkey === SYSVAR_CLOCK_PUBKEY.toBase58());
    if (!clockItem) throw new Error("snapshot Clock sysvar missing for " + poolId);
    const clockData = Buffer.from(clockItem.dataBase64, "base64");
    const blockTimestamp = Number(clockData.readBigInt64LE(32));
    const epoch = Number(clockData.readBigUInt64LE(16));
    if (epoch !== Number(sharedSnapshot.epoch) || blockTimestamp !== Number(sharedSnapshot.blockTimestamp)) {
      throw new Error("snapshot Clock metadata mismatch for " + poolId);
    }
    const epochInfo = {
      epoch,
      slotIndex: 0,
      slotsInEpoch: 432000,
      absoluteSlot: sharedSnapshot.slot,
      blockHeight: 0,
      transactionCount: 0,
    };

    const { poolInfo, computePoolInfo, tickData } = await raydium.clmm.getPoolInfoFromRpc(poolId);
    const dynamic = computePoolInfo.dynamicFeeInfo;
    const [extensionPda] = PublicKey.findProgramAddressSync(
      [Buffer.from("pool_tick_array_bitmap_extension"), new PublicKey(poolId).toBuffer()],
      computePoolInfo.programId,
    );
    const accountDigests = Object.fromEntries(
      sharedSnapshot.accounts.map((item) => [
        item.pubkey,
        digest(Buffer.from(item.dataBase64, "base64")),
      ]),
    );
    const tickArrayStartByAddress = new Map(
      Object.values(tickData[poolId] || {}).map((item) => [
        item.address.toBase58(),
        item.startTickIndex,
      ]),
    );
    const entry = {
      poolId,
      slot: sharedSnapshot.slot,
      sharedSnapshot,
      blockTimestamp,
      epoch,
      programId: computePoolInfo.programId.toBase58(),
      tickSpacing: computePoolInfo.tickSpacing,
      tickCurrent: computePoolInfo.tickCurrent,
      sqrtPriceX64: computePoolInfo.sqrtPriceX64.toString(),
      mintA: { address: poolInfo.mintA.address, decimals: poolInfo.mintA.decimals },
      mintB: { address: poolInfo.mintB.address, decimals: poolInfo.mintB.decimals },
      ammConfig: {
        tradeFeeRate: computePoolInfo.ammConfig.tradeFeeRate,
        protocolFeeRate: computePoolInfo.ammConfig.protocolFeeRate,
        fundFeeRate: computePoolInfo.ammConfig.fundFeeRate,
      },
      dynamicFeeInfo: dynamic ? {
        filterPeriod: dynamic.filterPeriod,
        decayPeriod: dynamic.decayPeriod,
        reductionFactor: dynamic.reductionFactor,
        dynamicFeeControl: dynamic.dynamicFeeControl,
        maxVolatilityAccumulator: dynamic.maxVolatilityAccumulator,
        tickSpacingIndexReference: dynamic.tickSpacingIndexReference,
        volatilityReference: dynamic.volatilityReference,
        volatilityAccumulator: dynamic.volatilityAccumulator,
        lastUpdateTimestamp: dynamic.lastUpdateTimestamp.toString(),
      } : null,
      accountDigests,
      poolDataDigest: accountDigests[poolId],
      extensionPda: extensionPda.toBase58(),
      tickArrayCount: Object.keys(tickData[poolId] || {}).length,
      quotes: [],
    };
    const directions = [
      { name: "A_TO_B", input: poolInfo.mintA, output: poolInfo.mintB },
      { name: "B_TO_A", input: poolInfo.mintB, output: poolInfo.mintA },
    ];
    for (const direction of directions) {
      const zeroForOne = direction.name === "A_TO_B";
      for (const [numerator, denominator] of [[1, 1000], [1, 100], [1, 10], [1, 1]]) {
        const amountIn = rawAmount(direction.input.decimals, numerator, denominator);
        try {
          const sdkRawQuote = PoolUtils.computeAmountOut({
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
          const formattedQuote = PoolUtils.computeAmountOutFormat({
            poolInfo: computePoolInfo,
            tickarrayBitmapExtension: computePoolInfo.exBitmapInfo,
            tickArrayCache: tickData[poolId],
            amountIn,
            tokenOut: direction.output,
            slippage: 0,
            epochInfo,
            blockTimestamp,
          });
          const executionPriceQ64 = sdkRawQuote.amountOut.amount
            .mul(new BN(2).pow(new BN(64)))
            .div(amountIn);
          const priceImpactBps = new Decimal(sdkRawQuote.priceImpact.numerator.toString())
            .div(sdkRawQuote.priceImpact.denominator.toString())
            .mul(10000)
            .toDecimalPlaces(0, Decimal.ROUND_HALF_UP)
            .toNumber();
          const nextInitializedTick = findNextInitializedTick(
            tickData[poolId],
            computePoolInfo.tickCurrent,
            computePoolInfo.tickSpacing,
            zeroForOne,
          );
          const effectiveExecutionPrice = new Decimal(sdkRawQuote.amountOut.amount.toString())
            .div(amountIn.toString())
            .mul(new Decimal(10).pow(direction.input.decimals))
            .div(new Decimal(10).pow(direction.output.decimals))
            .toFixed(18);
          entry.quotes.push({
            direction: direction.name,
            amountInRaw: amountIn.toString(),
            amountOutRaw: sdkRawQuote.amountOut.amount.toString(),
            feeRaw: sdkRawQuote.fee.toString(),
            sdkFormattedFeeRaw: formattedQuote.fee.raw.toString(),
            executionPriceQ64: executionPriceQ64.toString(),
            effectiveExecutionPrice,
            terminalPrice: sdkRawQuote.executionPrice.toString(),
            terminalSqrtPriceX64: sdkRawQuote.executionPriceX64.toString(),
            priceImpactBps,
            nextInitializedTick,
            allTrade: sdkRawQuote.allTrade,
            remainingAccounts: sdkRawQuote.remainingAccounts.map((key) => key.toBase58()),
            tickArraySequence: sdkRawQuote.remainingAccounts.map((key) => ({
              address: key.toBase58(),
              startTickIndex: tickArrayStartByAddress.get(key.toBase58()) ?? null,
            })),
          });
        } catch (error) {
          entry.quotes.push({
            direction: direction.name,
            amountInRaw: amountIn.toString(),
            error: String(error.message || error),
          });
        }
      }
    }
    out.pools.push(entry);
    restoreSnapshot();
  }
  process.stdout.write(JSON.stringify(out, null, 2) + "\n");
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
