import { Connection, Keypair, PublicKey, LAMPORTS_PER_SOL } from "@solana/web3.js";
import { getAssociatedTokenAddressSync } from "@solana/spl-token";
import BN from "bn.js";
import fs from "node:fs";
import { DlmmProClient } from "./src/index.ts";

const RPC = process.env.SOLANA_DEVNET_RPC || "https://api.devnet.solana.com";
const PROGRAM_ID = new PublicKey("dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n");
const WSOL = new PublicKey("So11111111111111111111111111111111111111112");
const POOL_DISC = "hQrXeCntzbV";
const connection = new Connection(RPC, "confirmed");
const client = new DlmmProClient(connection, "confirmed");
const result = {
  cluster: "devnet",
  rpc: RPC,
  programId: PROGRAM_ID.toBase58(),
  sdkVersion: "0.1.4",
  sdkCommit: "908b1d8c46c26b86b0b42ad3ce2a6db787a238a8",
  startedAt: new Date().toISOString(),
  poolCount: 0,
  candidates: [],
  quote: null,
  simulation: null,
  execution: null,
  warnings: [],
};

try {
  const slot = await connection.getSlot("confirmed");
  result.slotAtStart = slot;
  const poolAccounts = await connection.getProgramAccounts(PROGRAM_ID, {
    commitment: "confirmed",
    filters: [{ memcmp: { offset: 0, bytes: POOL_DISC } }],
  });
  result.poolCount = poolAccounts.length;

  const candidates = [];
  for (const account of poolAccounts) {
    try {
      const pool = client.program.coder.accounts.decode("pool", account.account.data);
      const xIsWsol = pool.tokenXMint.equals(WSOL);
      const yIsWsol = pool.tokenYMint.equals(WSOL);
      if (!xIsWsol && !yIsWsol) continue;
      candidates.push({
        address: account.pubkey,
        pool,
        swapForY: xIsWsol,
        inputMint: WSOL,
        outputMint: xIsWsol ? pool.tokenYMint : pool.tokenXMint,
      });
    } catch (e) {
      result.warnings.push("Pool decode failed for " + account.pubkey.toBase58() + ": " + String(e));
    }
  }
  result.wsolCandidateCount = candidates.length;

  if (!process.env.DEVNET_TEST_KEYPAIR) {
    throw new Error("DEVNET_TEST_KEYPAIR is required. Refusing to generate an ephemeral signer; set it to the explicitly funded disposable Devnet keypair file.");
  }
  if (!fs.existsSync(process.env.DEVNET_TEST_KEYPAIR)) {
    throw new Error("DEVNET_TEST_KEYPAIR file does not exist: " + process.env.DEVNET_TEST_KEYPAIR);
  }
  const wallet = Keypair.fromSecretKey(
    Uint8Array.from(JSON.parse(fs.readFileSync(process.env.DEVNET_TEST_KEYPAIR, "utf8"))),
  );
  result.testWallet = wallet.publicKey.toBase58();

  let chosen = null;
  for (const candidate of candidates.slice(0, 30)) {
    for (const rawAmount of ["1000000", "250000", "50000"]) {
      const inputAmount = new BN(rawAmount);
      try {
        const quoted = await client.pool.quoteExactIn({
          pool: candidate.address,
          inputAmount,
          swapForY: candidate.swapForY,
          swapper: wallet.publicKey,
          maxTickArrays: 8,
        });
        const q = quoted.quote;
        const qSummary = {
          pool: candidate.address.toBase58(),
          tokenXMint: candidate.pool.tokenXMint.toBase58(),
          tokenYMint: candidate.pool.tokenYMint.toBase58(),
          swapForY: candidate.swapForY,
          inputAmount: inputAmount.toString(),
          consumedInAmount: q.consumedInAmount.toString(),
          transferFeeIn: q.transferFeeIn.toString(),
          amountLeft: q.amountLeft.toString(),
          grossOutAmount: q.outAmount.toString(),
          transferFeeOut: q.transferFeeOut.toString(),
          netOutAmount: q.transferFeeExcludedOutAmount.toString(),
          mmFee: q.mmFee.toString(),
          limitOrderFee: q.limitOrderFee.toString(),
          protocolFee: q.protocolFee.toString(),
          hostFee: q.hostFee.toString(),
          partnerFee: q.partnerFee.toString(),
          feesOnTokenX: q.feesOnTokenX,
          nextSqrtPrice: q.nextSqrtPrice.toString(),
          nextTickId: q.nextTickId,
          nextLiquidity: q.nextLiquidity.toString(),
          consumedTickArrayIndexes: q.consumedTickArrayIndexes,
          tickArrays: quoted.tickArrays.map((x) => x.toBase58()),
          tickArrayBitmapExtension: quoted.tickArrayBitmapExtension?.toBase58() ?? null,
        };
        result.candidates.push(qSummary);
        if (q.amountLeft.isZero() && q.transferFeeExcludedOutAmount.gt(new BN(0))) {
          chosen = { candidate, inputAmount, quoted, qSummary, wallet };
          break;
        }
      } catch (e) {
        result.warnings.push("Quote failed for " + candidate.address.toBase58() + " amount " + rawAmount + ": " + String(e));
      }
    }
    if (chosen) break;
  }

  if (!chosen) {
    result.warnings.push("No WSOL pool produced a complete non-zero quote. No simulation or transaction was attempted.");
  } else {
    result.quote = chosen.qSummary;
    const balance = await connection.getBalance(chosen.wallet.publicKey, "confirmed");
    result.walletBalanceLamports = balance;
    if (balance < Math.round(0.2 * LAMPORTS_PER_SOL)) {
      throw new Error("Disposable Devnet wallet is not funded. Fund " + chosen.wallet.publicKey.toBase58() + " with at least 0.2 SOL using https://faucet.solana.com, then rerun. Current balance: " + balance + " lamports.");
    }

    const minimumOutputAmount = chosen.quoted.quote.transferFeeExcludedOutAmount.muln(9900).divn(10000);
    const { tx } = await client.pool.swap({
      pool: chosen.candidate.address,
      tokenXMint: chosen.candidate.pool.tokenXMint,
      tokenYMint: chosen.candidate.pool.tokenYMint,
      user: chosen.wallet.publicKey,
      swapForY: chosen.candidate.swapForY,
      tickArrays: chosen.quoted.tickArrays,
      tickArrayBitmapExtension: chosen.quoted.tickArrayBitmapExtension,
      parameters: {
        inputAmount: chosen.inputAmount,
        minimumOutputAmount,
      },
    });

    const latest = await connection.getLatestBlockhash("confirmed");
    tx.feePayer = chosen.wallet.publicKey;
    tx.recentBlockhash = latest.blockhash;
    tx.sign(chosen.wallet);
    const wire = tx.serialize();
    result.transaction = {
      instructionCount: tx.instructions.length,
      serializedBytes: wire.length,
      minimumOutputAmount: minimumOutputAmount.toString(),
      blockhash: latest.blockhash,
    };

    const sim = await connection.simulateTransaction(tx, {
      commitment: "confirmed",
      sigVerify: true,
      replaceRecentBlockhash: false,
    });
    result.simulation = {
      err: sim.value.err,
      unitsConsumed: sim.value.unitsConsumed ?? null,
      logs: sim.value.logs ?? [],
      returnData: sim.value.returnData ?? null,
    };

    if (sim.value.err === null) {
      const signature = await connection.sendRawTransaction(wire, {
        skipPreflight: false,
        maxRetries: 3,
      });
      const confirmation = await connection.confirmTransaction(
        { signature, blockhash: latest.blockhash, lastValidBlockHeight: latest.lastValidBlockHeight },
        "confirmed",
      );
      const outputMint = chosen.qSummary.swapForY ? chosen.candidate.pool.tokenYMint : chosen.candidate.pool.tokenXMint;
      const outputMintInfo = await connection.getAccountInfo(outputMint, "confirmed");
      const outputTokenProgram = outputMintInfo?.owner;
      const outputAta = getAssociatedTokenAddressSync(
        outputMint,
        chosen.wallet.publicKey,
        true,
        outputTokenProgram,
      );
      let outputBalance = null;
      try { outputBalance = await connection.getTokenAccountBalance(outputAta, "confirmed"); } catch {}
      result.execution = {
        signature,
        confirmation: confirmation.value ?? confirmation,
        outputTokenAccount: outputAta.toBase58(),
        outputBalance: outputBalance?.value ?? null,
      };
      if (process.env.DEVNET_TEST_KEYPAIR && fs.existsSync(process.env.DEVNET_TEST_KEYPAIR)) {
        fs.unlinkSync(process.env.DEVNET_TEST_KEYPAIR);
        result.disposableKeypairDeleted = true;
      }
    } else {
      result.warnings.push("Simulation failed; transaction was not submitted.");
    }
  }
} catch (e) {
  result.fatalError = String(e);
}

result.finishedAt = new Date().toISOString();
const outPath = new URL("./DEVNET-DLMM-PRO-SMOKE-RESULT.json", import.meta.url);
fs.writeFileSync(outPath, JSON.stringify(result, null, 2));
console.log(JSON.stringify(result, null, 2));
