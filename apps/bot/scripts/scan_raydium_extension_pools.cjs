const { Connection, PublicKey } = require("@solana/web3.js");

const endpoint = process.env.DEVNET_RPC_HTTP_URL || "https://api.devnet.solana.com";
const programId = new PublicKey("DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH");
const discriminator = Buffer.from("3c9624db61808b99", "hex");
const EXT_LEN = 1832;
const TICK_ARRAY_SIZE = 60;
const BITMAP_BITS = 512;

function startsFromExtension(data, spacing) {
  const ticksPerArray = TICK_ARRAY_SIZE * spacing;
  const bitmapSpan = BITMAP_BITS * ticksPerArray;
  const starts = [];
  for (let bitmap = 0; bitmap < 14; bitmap++) {
    for (let bit = 0; bit < BITMAP_BITS; bit++) {
      const byteIndex = Math.floor(bit / 8);
      const bitMask = 1 << (bit % 8);
      const positiveByte = data[40 + bitmap * 64 + byteIndex];
      const negativeByte = data[936 + bitmap * 64 + byteIndex];
      if ((positiveByte & bitMask) !== 0) {
        starts.push(bitmapSpan * (bitmap + 1) + bit * ticksPerArray);
      }
      if ((negativeByte & bitMask) !== 0) {
        starts.push(-(bitmapSpan * (bitmap + 2) - bit * ticksPerArray));
      }
    }
  }
  return starts.sort((a, b) => a - b);
}

(async () => {
  const connection = new Connection(endpoint, "confirmed");
  const accounts = await connection.getProgramAccounts(programId, {
    filters: [{ dataSize: EXT_LEN }],
  });
  const extensions = accounts.filter(({ account }) =>
    account.data.length === EXT_LEN && account.data.subarray(0, 8).equals(discriminator)
    && account.data.subarray(40).some((byte) => byte !== 0),
  );
  const poolIds = [...new Set(extensions.map(({ account }) =>
    new PublicKey(account.data.subarray(8, 40)).toBase58(),
  ))];
  const extByPool = new Map(extensions.map(({ pubkey, account }) => [
    new PublicKey(account.data.subarray(8, 40)).toBase58(),
    { extensionAddress: pubkey.toBase58(), data: account.data },
  ]));
  const poolInfos = [];
  for (let offset = 0; offset < poolIds.length; offset += 100) {
    const ids = poolIds.slice(offset, offset + 100).map((id) => new PublicKey(id));
    const response = await connection.getMultipleAccountsInfoAndContext(ids, "confirmed");
    for (let i = 0; i < ids.length; i++) {
      const account = response.value[i];
      if (!account || account.data.length < 273) continue;
      const data = account.data;
      const tickSpacing = data.readUInt16LE(235);
      const tickCurrent = data.readInt32LE(269);
      if (!tickSpacing) continue;
      const ticksPerArray = TICK_ARRAY_SIZE * tickSpacing;
      const bitmapSpan = BITMAP_BITS * ticksPerArray;
      const currentStart = Math.floor(tickCurrent / ticksPerArray) * ticksPerArray;
      const extension = extByPool.get(ids[i].toBase58());
      const starts = startsFromExtension(extension.data, tickSpacing);
      const currentStartIsExtension = currentStart >= bitmapSpan || currentStart < -bitmapSpan;
      const currentStartInitialized = starts.includes(currentStart);
      const direction = tickCurrent >= 0 ? "B_TO_A" : "A_TO_B";
      const directional = starts.filter((start) => direction === "B_TO_A" ? start >= currentStart : start <= currentStart);
      directional.sort((a, b) => Math.abs(a - currentStart) - Math.abs(b - currentStart));
      const [expectedPda] = PublicKey.findProgramAddressSync(
        [Buffer.from("pool_tick_array_bitmap_extension"), ids[i].toBuffer()],
        programId,
      );
      poolInfos.push({
        poolId: ids[i].toBase58(),
        extensionAddress: extension.extensionAddress,
        extensionPdaMatches: expectedPda.toBase58() === extension.extensionAddress,
        tickSpacing,
        tickCurrent,
        currentStart,
        bitmapSpan,
        extensionInitializedArrayCount: starts.length,
        currentStartIsExtension,
        currentStartInitialized,
        nearestDirectionalExtensionStarts: directional.slice(0, 8),
      });
    }
  }
  poolInfos.sort((a, b) =>
    Number(b.currentStartIsExtension && b.currentStartInitialized)
      - Number(a.currentStartIsExtension && a.currentStartInitialized)
    || Math.abs(a.nearestDirectionalExtensionStarts[0] ?? 1e9)
      - Math.abs(b.nearestDirectionalExtensionStarts[0] ?? 1e9),
  );
  process.stdout.write(JSON.stringify({
    cluster: "devnet",
    programId: programId.toBase58(),
    scannedExtensionAccounts: accounts.length,
    nonEmptyExtensionAccounts: extensions.length,
    uniquePoolStatesFound: poolInfos.length,
    pools: poolInfos.slice(0, 40),
  }, null, 2) + "\n");
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
