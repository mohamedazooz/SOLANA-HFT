const { createHash } = require("crypto");
const { Connection, PublicKey, SYSVAR_CLOCK_PUBKEY } = require("@solana/web3.js");
const { Raydium, PoolUtils } = require("@raydium-io/raydium-sdk-v2");
const BN = require("bn.js");
const Decimal = require("decimal.js");

const endpoint = process.env.DEVNET_RPC_HTTP_URL || "https://api.devnet.solana.com";
const poolIds = [
  "5TWCQFnBzRm4qkSScLqBP3VhoZ6TdzFAKBpmsbaqgSjB",
  "2FykG8wneJaep7cx3vurqWTKYp7mUXtHiAQfqcu3xRfq",
];
const rawAmount = (decimals, numerator, denominator) =>
  new BN(10).pow(new BN(decimals)).muln(numerator).divn(denominator);

function digest(data) {
  return createHash("sha256").update(data).digest("hex");
}

async function readDigests(connection, keys) {
  const unique = [...new Map(keys.map((key) => [key.toBase58(), key])).values()];
  const response = await connection.getMultipleAccountsInfoAndContext(unique, "confirmed");
  const accounts = Object.fromEntries(unique.map((key, index) => [
    key.toBase58(),
    response.value[index],
  ]));
  const digests = Object.fromEntries(unique.map((key, index) => [
    key.toBase58(),
    response.value[index] ? digest(response.value[index].data) : null,
  ]));
  return { slot: response.context.slot, accounts, digests };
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
  const out = {
    cluster: "devnet",
    sdk: "@raydium-io/raydium-sdk-v2",
    sdkVersion: require("@raydium-io/raydium-sdk-v2/package.json").version,
    pools: [],
  };

  for (const poolId of poolIds) {
    const sdkPoolLoadSlotStart = await connection.getSlot("confirmed");
    const { poolInfo, computePoolInfo, tickData } = await raydium.clmm.getPoolInfoFromRpc(poolId);
    const sdkPoolLoadSlotEnd = await connection.getSlot("confirmed");
    const dynamic = computePoolInfo.dynamicFeeInfo;
    const tickArrays = Object.values(tickData[poolId] || {})
      .map((entry) => entry.address)
      .filter(Boolean);
    const [extensionPda] = PublicKey.findProgramAddressSync(
      [Buffer.from("pool_tick_array_bitmap_extension"), new PublicKey(poolId).toBuffer()],
      computePoolInfo.programId,
    );
    const digestKeys = [new PublicKey(poolId), extensionPda, ...tickArrays, SYSVAR_CLOCK_PUBKEY];
    const tickArrayStartByAddress = new Map(
      Object.values(tickData[poolId] || {}).map((entry) => [
        entry.address.toBase58(), entry.startTickIndex,
      ]),
    );
    const snapshotBefore = await readDigests(connection, digestKeys);
    const clockAccount = snapshotBefore.accounts[SYSVAR_CLOCK_PUBKEY.toBase58()];
    if (!clockAccount) throw new Error("Devnet Clock sysvar unavailable");
    const blockTimestamp = Number(clockAccount.data.readBigInt64LE(32));
    const clockEpoch = Number(clockAccount.data.readBigUInt64LE(16));
    if (clockEpoch !== epochInfo.epoch) {
      throw new Error("SDK epoch does not match the Clock sysvar; retry the parity run");
    }
    const entry = {
      poolId,
      slot: snapshotBefore.slot,
      sdkPoolLoadSlotStart,
      sdkPoolLoadSlotEnd,
      blockTimestamp,
      epoch: clockEpoch,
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
      accountDigests: snapshotBefore.digests,
      poolDataDigest: snapshotBefore.digests[poolId],
      extensionAccountData: snapshotBefore.accounts[extensionPda.toBase58()] ? {
        owner: snapshotBefore.accounts[extensionPda.toBase58()].owner.toBase58(),
        dataBase64: snapshotBefore.accounts[extensionPda.toBase58()].data.toString("base64"),
      } : null,
      extensionPda: extensionPda.toBase58(),
      tickArrayCount: tickArrays.length,
      quotes: [],
    };
    const directions = [
      { name: "A_TO_B", input: poolInfo.mintA, output: poolInfo.mintB },
      { name: "B_TO_A", input: poolInfo.mintB, output: poolInfo.mintA },
    ];
    for (const direction of directions) {
      for (const [numerator, denominator] of [[1, 1000], [1, 100], [1, 10], [1, 1]]) {
        const amountIn = rawAmount(direction.input.decimals, numerator, denominator);
        try {
          // Use the raw BN fee from computeAmountOut. In SDK V2 0.2.87-alpha,
          // computeAmountOutFormat wraps that BN in TokenAmount and its `fee.raw`
          // currently resolves to zero on these pools, while the raw fee is non-zero.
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
          const quote = PoolUtils.computeAmountOutFormat({
            poolInfo: computePoolInfo,
            tickarrayBitmapExtension: computePoolInfo.exBitmapInfo,
            tickArrayCache: tickData[poolId],
            amountIn,
            tokenOut: direction.output,
            slippage: 0,
            epochInfo,
            blockTimestamp,
          });
          entry.quotes.push({
            direction: direction.name,
            amountInRaw: amountIn.toString(),
            amountOutRaw: sdkRawQuote.amountOut.amount.toString(),
            feeRaw: sdkRawQuote.fee.toString(),
            sdkFormattedFeeRaw: quote.fee.raw.toString(),
            executionPrice: sdkRawQuote.executionPrice.toString(),
            executionPriceX64: sdkRawQuote.executionPriceX64.toString(),
            priceImpact: sdkRawQuote.priceImpact.toFixed(),
            feeOn: computePoolInfo.accInfo.feeOn,
            feeObjectType: quote.fee.constructor.name,
            feeRawType: typeof quote.fee.raw,
            feeString: quote.fee.toString(),
            realInputFeeRaw: quote.realAmountIn.fee?.raw?.toString() ?? null,
            outputTransferFeeRaw: quote.amountOut.fee?.raw?.toString() ?? null,
            realInputRaw: quote.realAmountIn.amount.raw.toString(),

            allTrade: quote.allTrade,
            remainingAccounts: quote.remainingAccounts.map((key) => key.toBase58()),
            tickArraySequence: quote.remainingAccounts.map((key) => ({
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
    const snapshotAfter = await readDigests(connection, digestKeys);
    entry.slotAfter = snapshotAfter.slot;
    const changedAccountKeys = Object.keys(snapshotBefore.digests).filter(
      (key) => key !== SYSVAR_CLOCK_PUBKEY.toBase58()
        && snapshotBefore.digests[key] !== snapshotAfter.digests[key],
    );
    // This second read is diagnostic only. A live pool is expected to change;
    // it does not invalidate a quote computed from the SDK's in-memory objects.
    // Cross-adapter parity is gated separately using the account digests
    // captured by both harnesses.
    entry.accountStateChangedDuringMeasurement = changedAccountKeys.length > 0;
    entry.changedAccountKeys = changedAccountKeys;
    out.pools.push(entry);
  }
  process.stdout.write(JSON.stringify(out, null, 2) + "\n");
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
