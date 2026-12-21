const { createHash } = require("crypto");
const fs = require("fs");
const { Connection, PublicKey, SYSVAR_CLOCK_PUBKEY } = require("@solana/web3.js");
const { Raydium, PoolUtils } = require("@raydium-io/raydium-sdk-v2");
const BN = require("bn.js");
const Decimal = require("decimal.js");

const endpoint = process.env.RAYDIUM_RPC_HTTP_URL
  || process.env.DEVNET_RPC_HTTP_URL
  || "https://api.devnet.solana.com";
const requestedCluster = (process.env.RAYDIUM_NETWORK
  || (endpoint.includes("devnet") ? "devnet" : "mainnet")).toLowerCase();
const cluster = requestedCluster === "mainnet-beta" ? "mainnet" : requestedCluster;
if (cluster !== "devnet" && cluster !== "mainnet") {
  throw new Error("RAYDIUM_NETWORK must be devnet or mainnet");
}
const defaultDevnetPools = [
  "5TWCQFnBzRm4qkSScLqBP3VhoZ6TdzFAKBpmsbaqgSjB",
  "2FykG8wneJaep7cx3vurqWTKYp7mUXtHiAQfqcu3xRfq",
];
const configuredPoolIds = process.env.RAYDIUM_PARITY_POOL_IDS
  || (cluster.toLowerCase() === "devnet" ? defaultDevnetPools.join(",") : "");
if (!configuredPoolIds.trim()) {
  throw new Error("RAYDIUM_PARITY_POOL_IDS is required for mainnet parity; refusing Devnet pool defaults");
}
const poolIds = configuredPoolIds.split(",").map((value) => value.trim()).filter(Boolean);
const rawAmount = (decimals, numerator, denominator) =>
  new BN(10).pow(new BN(decimals)).muln(numerator).divn(denominator);

function digest(data) {
  return createHash("sha256").update(data).digest("hex");
}

function deriveTickArrayPda(poolId, startTickIndex, programId) {
  const startBytes = Buffer.alloc(4);
  startBytes.writeInt32BE(startTickIndex, 0);
  return PublicKey.findProgramAddressSync(
    [Buffer.from("tick_array"), poolId.toBuffer(), startBytes],
    programId,
  )[0];
}

function findNextInitializedTick(tickArrayCache, tickCurrent, tickSpacing, zeroForOne) {
  const candidates = [];
  for (const array of Object.values(tickArrayCache || {})) {
    for (let index = 0; index < (array.ticks || []).length; index += 1) {
      const tick = array.ticks[index];
      const gross = tick.liquidityGross;
      if (!gross || new BN(gross.toString()).isZero()) continue;
      const tickIndex = array.startTickIndex + index * tickSpacing;
      if (zeroForOne ? tickIndex <= tickCurrent : tickIndex > tickCurrent) candidates.push(tickIndex);
    }
  }
  candidates.sort(zeroForOne ? (a, b) => b - a : (a, b) => a - b);
  return candidates.length ? candidates[0] : null;
}
async function readDigests(connection, keys) {
  const unique = [...new Map(keys.map((key) => [key.toBase58(), key])).values()];
  if (unique.length > 100) throw new Error("shared snapshot has " + unique.length + " accounts; RPC getMultipleAccounts limit is 100");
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


function nextInitializedTickFromCache(tickData, currentTick, zeroForOne) {
  const candidates = [];
  for (const array of Object.values(tickData || {})) {
    for (const tick of array.ticks || []) {
      const gross = tick.liquidityGross;
      const orders = tick.ordersAmount;
      const partial = tick.partFilledOrdersRemaining;
      const initialized = (gross && !gross.isZero())
        || (orders && !orders.isZero())
        || (partial && !partial.isZero());
      if (initialized) candidates.push(Number(tick.tick));
    }
  }
  const unique = [...new Set(candidates)];
  const directional = unique.filter((tick) => zeroForOne ? tick <= currentTick : tick > currentTick);
  directional.sort((a, b) => zeroForOne ? b - a : a - b);
  return directional.length ? directional[0] : null;
}

function installImmutableSnapshotRpc(connection, snapshot) {
  const methodNames = ["getMultipleAccountsInfo", "getMultipleAccountsInfoAndContext", "getAccountInfo", "getAccountInfoAndContext", "getSlot", "getProgramAccounts"];
  const originalMethods = Object.fromEntries(methodNames.map((name) => [name, connection[name]]));
  const accountMap = new Map(snapshot.accounts.map((entry) => [entry.pubkey, entry]));
  const toAccountInfo = (pubkey) => {
    const key = pubkey.toBase58();
    const entry = accountMap.get(key);
    // Solana RPC returns null for an uninitialized/absent optional PDA.
    // Preserve that exact behavior instead of turning every absent extension
    // or unused TickArray into a transport error.
    if (!entry) return null;
    return {
      data: Buffer.from(entry.dataBase64, "base64"),
      executable: entry.executable,
      lamports: entry.lamports,
      owner: new PublicKey(entry.owner),
      rentEpoch: entry.rentEpoch,
    };
  };
  connection.getMultipleAccountsInfo = async (pubkeys) => pubkeys.map(toAccountInfo);
  connection.getMultipleAccountsInfoAndContext = async (pubkeys) => ({
    context: { slot: snapshot.slot },
    value: pubkeys.map(toAccountInfo),
  });
  connection.getAccountInfo = async (pubkey) => toAccountInfo(pubkey);
  connection.getAccountInfoAndContext = async (pubkey) => ({
    context: { slot: snapshot.slot },
    value: toAccountInfo(pubkey),
  });
  connection.getSlot = async () => snapshot.slot;
  connection.getProgramAccounts = async () => {
    throw new Error("getProgramAccounts is forbidden after shared snapshot freeze");
  };
  return () => {
    for (const name of methodNames) connection[name] = originalMethods[name];
  };
}

(async () => {
  const connection = new Connection(endpoint, "confirmed");
  const genesisHash = await connection.getGenesisHash();
  const expectedGenesis = cluster === "devnet"
    ? "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG"
    : "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
  if (genesisHash !== expectedGenesis) {
    throw new Error(
      "RAYDIUM_NETWORK=" + cluster + " does not match RPC genesis hash " + genesisHash,
    );
  }
  const raydium = await Raydium.load({ connection, owner: undefined, cluster, disableFeatureCheck: true, disableLoadToken: true });
  const epochInfo = await raydium.fetchEpochInfo();
  const liveRpc = Object.fromEntries(["getMultipleAccountsInfo", "getMultipleAccountsInfoAndContext", "getAccountInfo", "getAccountInfoAndContext", "getSlot", "getProgramAccounts"].map((name) => [name, connection[name].bind(connection)]));
  const out = {
    cluster,
    genesisHash,
    sdk: "@raydium-io/raydium-sdk-v2",
    sdkVersion: require("@raydium-io/raydium-sdk-v2/package.json").version,
    pools: [],
  };

  for (const poolId of poolIds) {
    // Restore live RPC methods before starting a new pool snapshot.
    Object.assign(connection, liveRpc);
    const sdkPoolLoadSlotStart = await connection.getSlot("confirmed");
    let { poolInfo, computePoolInfo, tickData } = await raydium.clmm.getPoolInfoFromRpc(poolId);
    const sdkPoolLoadSlotEnd = await connection.getSlot("confirmed");
    const tickArrays = Object.values(tickData[poolId] || {})
      .map((entry) => entry.address)
      .filter(Boolean);
    const poolPublicKey = new PublicKey(poolId);
    const [extensionPda] = PublicKey.findProgramAddressSync(
      [Buffer.from("pool_tick_array_bitmap_extension"), poolPublicKey.toBuffer()],
      computePoolInfo.programId,
    );
    // Rust discovery can request initialized directional TickArray PDAs that
    // the SDK's initial tickData cache did not materialize. Include the bounded
    // active+directional candidate set in the immutable shared snapshot so Rust
    // never tries to fetch a missing optional account after the snapshot freeze.
    const tickArraySpan = computePoolInfo.tickSpacing * 60;
    if (!Number.isInteger(tickArraySpan) || tickArraySpan <= 0) {
      throw new Error("invalid Raydium tick-array span");
    }
    const activeArrayStart = Math.floor(computePoolInfo.tickCurrent / tickArraySpan) * tickArraySpan;
    const candidateTickArrayStarts = new Set();
    for (let index = 0; index < 8; index += 1) {
      candidateTickArrayStarts.add(activeArrayStart - index * tickArraySpan);
      candidateTickArrayStarts.add(activeArrayStart + index * tickArraySpan);
    }
    const candidateTickArrayEntries = [...candidateTickArrayStarts].map((startTickIndex) => ({
      startTickIndex,
      address: deriveTickArrayPda(poolPublicKey, startTickIndex, computePoolInfo.programId),
    }));
    const candidateTickArrayKeys = candidateTickArrayEntries.map((entry) => entry.address);
    const fixedSnapshotKeys = [
      new PublicKey(poolId),
      computePoolInfo.ammConfig.id,
      computePoolInfo.observationId,
      new PublicKey(poolInfo.mintA.address),
      new PublicKey(poolInfo.mintB.address),
      computePoolInfo.vaultA,
      computePoolInfo.vaultB,
      computePoolInfo.exBitmapAccount,
      ...computePoolInfo.rewardInfos.map((reward) => reward.mint).filter((mint) => !mint.equals(PublicKey.default)),
    ];
    const digestKeys = [
      ...fixedSnapshotKeys,
      extensionPda,
      ...tickArrays,
      ...candidateTickArrayKeys,
      SYSVAR_CLOCK_PUBKEY,
    ];
    const tickArrayStartByAddress = new Map([
      ...Object.values(tickData[poolId] || {}).map((entry) => [
        entry.address.toBase58(), entry.startTickIndex,
      ]),
      ...candidateTickArrayEntries.map((entry) => [
        entry.address.toBase58(),
        entry.startTickIndex,
      ]),
    ]);
    const snapshotBefore = await readDigests(connection, digestKeys);
    const clockAccount = snapshotBefore.accounts[SYSVAR_CLOCK_PUBKEY.toBase58()];
    if (!clockAccount) throw new Error("Devnet Clock sysvar unavailable");
    const blockTimestamp = Number(clockAccount.data.readBigInt64LE(32));
    const clockEpoch = Number(clockAccount.data.readBigUInt64LE(16));
    if (clockEpoch !== epochInfo.epoch) {
      throw new Error("SDK epoch does not match the Clock sysvar; retry the parity run");
    }
    const sharedSnapshot = {
      format: "solana-hft-raydium-snapshot-v1",
      poolId,
      slot: snapshotBefore.slot,
      blockTimestamp,
      epoch: clockEpoch,
      accounts: Object.entries(snapshotBefore.accounts).filter(([, account]) => account !== null).map(([pubkey, account]) => ({
        pubkey,
        owner: account.owner.toBase58(),
        dataBase64: account.data.toString("base64"),
        lamports: account.lamports,
        executable: account.executable,
        rentEpoch: account.rentEpoch,
      })),
    };
    const restoreSnapshotRpc = installImmutableSnapshotRpc(connection, sharedSnapshot);
    const sharedLoaded = await raydium.clmm.getPoolInfoFromRpc(poolId);
    poolInfo = sharedLoaded.poolInfo;
    computePoolInfo = sharedLoaded.computePoolInfo;
    tickData = sharedLoaded.tickData;
    const dynamic = computePoolInfo.dynamicFeeInfo;
    const sharedPoolAccount = sharedSnapshot.accounts.find((account) => account.pubkey === poolId);
    if (!sharedPoolAccount || digest(Buffer.from(sharedPoolAccount.dataBase64, "base64")) !== snapshotBefore.digests[poolId]) {
      throw new Error("immutable snapshot pool digest changed while freezing");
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
      sharedSnapshot,
      poolDataDigest: snapshotBefore.digests[poolId],
      extensionAccountData: snapshotBefore.accounts[extensionPda.toBase58()] ? {
        owner: snapshotBefore.accounts[extensionPda.toBase58()].owner.toBase58(),
        dataBase64: snapshotBefore.accounts[extensionPda.toBase58()].data.toString("base64"),
      } : null,
      extensionPda: extensionPda.toBase58(),
      tickArrayCount: tickArrays.length,
      candidateTickArrayCount: candidateTickArrayKeys.length,
      quotes: [],
    };
    const directions = [
      { name: "A_TO_B", input: poolInfo.mintA, output: poolInfo.mintB },
      { name: "B_TO_A", input: poolInfo.mintB, output: poolInfo.mintA },
    ];
    for (const direction of directions) {
      for (const [numerator, denominator] of [[1, 1000], [1, 100], [1, 10], [1, 1]]) {
        const amountIn = rawAmount(direction.input.decimals, numerator, denominator);
        // The raw SDK result is canonical for amount, fee and swap traversal.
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
        // The formatted wrapper is diagnostic only: SDK V2 may expose a zero
        // TokenAmount fee even when the raw BN fee is non-zero.
        let sdkFormattedFeeRaw = null;
        try {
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
          sdkFormattedFeeRaw = formattedQuote.fee.raw.toString();
        } catch (formatError) {
          sdkFormattedFeeRaw = "FORMAT_ERROR:" + formatError.message;
        }
        const zeroForOne = direction.name === "A_TO_B";
        const nextInitializedTick = findNextInitializedTick(
          tickData[poolId],
          computePoolInfo.tickCurrent,
          computePoolInfo.tickSpacing,
          zeroForOne,
        );
        const executionPriceQ64 = sdkRawQuote.amountOut.amount
          .mul(new BN(2).pow(new BN(64)))
          .div(amountIn);
        const priceImpactBps = new Decimal(sdkRawQuote.priceImpact.numerator.toString())
          .div(sdkRawQuote.priceImpact.denominator.toString())
          .mul(10000)
          .toDecimalPlaces(0, Decimal.ROUND_HALF_UP)
          .toNumber();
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
          sdkFormattedFeeRaw,
          executionPriceQ64: executionPriceQ64.toString(),
          effectiveExecutionPrice,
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
    restoreSnapshotRpc();
  }
  const serialized = JSON.stringify(out, null, 2) + "\n";
  if (process.env.RAYDIUM_SHARED_SNAPSHOT_OUT) {
    fs.writeFileSync(process.env.RAYDIUM_SHARED_SNAPSHOT_OUT, serialized);
  }
  process.stdout.write(serialized);
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
