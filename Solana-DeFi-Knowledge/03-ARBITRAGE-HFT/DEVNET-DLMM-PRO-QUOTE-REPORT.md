# DLMM Pro Devnet Quote Smoke Test

**Result:** real Devnet quote succeeded. Simulation and transaction execution are prepared but waiting for the disposable Devnet signer to be funded.

## Environment

- Cluster: Solana Devnet
- SDK: `@meteora-ag/dlmm-pro-sdk 0.1.4`
- SDK commit: `908b1d8c46c26b86b0b42ad3ce2a6db787a238a8`
- Program: `dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n`
- Pool accounts discovered: 249
- WSOL pools decoded: 223
- Slot sampled immediately before pool discovery: `531681263`

## Selected Devnet pool

- Pool: `14dugAq7TcLCLpbbcPUQGHbfMtKFXAxL8aDRSnQqKs3J`
- Token X: `EVY9jms5xqkqGt5M3NL8x6wVsDx5X1A42bYTVpQ7Ywqa` (6 decimals)
- Token Y: wrapped SOL `So11111111111111111111111111111111111111112` (9 decimals)
- Direction: Token Y (WSOL) → Token X (EVY9)
- Input: `1,000,000` lamports = `0.001 SOL`
- Tick array: `EFP82j6UFNPY1FkiA8mMbdqJeF8YdV3AvJmMP3dnLqcs`
- Tick-array bitmap extension: not required for this quote.
- Consumed tick-array index: `-6`

## Quote output

| Field | Raw result |
|---|---:|
| Input amount | 1,000,000 |
| Consumed input | 1,000,000 |
| Input transfer fee | 0 |
| Amount left | 0 |
| Gross output | 849,179,579 |
| Output transfer fee | 0 |
| Net output | 849,179,579 |
| MM fee | 8,000 |
| Protocol fee | 2,000 |
| Limit-order fee | 0 |
| Host fee | 0 |
| Partner fee | 0 |
| Fees on token X | false |
| Next tick ID | -67,546 |
| Next sqrt price | 629890860617945887 |
| Next liquidity | 226820060914 |

With 6 decimals, the raw net output is **849.179579 EVY9** for 0.001 WSOL. This is a test-token quote, not a price/profitability signal.

The quote consumed the entire input (`amountLeft = 0`) and returned one tick array. The quote calculated MM and protocol fee components separately.

## Simulation and execution status

The runner successfully:
- discovered and decoded the live Devnet pools;
- found 223 pools containing WSOL;
- selected the pool above;
- generated the quote using the pinned SDK;
- loaded the disposable signer and checked its live balance.

The disposable wallet balance is currently 0 lamports. The public Devnet RPC's built-in airdrop returned HTTP 410 (faucet closed). Therefore:
- no funded signer was available;
- no transaction simulation was run;
- no transaction was submitted;
- no token-balance delta was observed.

This is a successful **Devnet quote smoke test**, not a simulation or execution test.

## Disposable signer — funding required

- Public key: `J13x2a6EBEpoBpYbcQkwWWoEd1vWp953xutAXXdKVAWW`
- Required balance: at least 0.2 SOL on **Devnet only**; 0.5 SOL recommended for ATA rent, wrapping and transaction fees.
- Faucet: https://faucet.solana.com
- The private key is stored only in the local user's Windows Temp directory with a restrictive ACL. It is not included in this knowledge base, Git, logs or result JSON.
- The runner deletes the local keypair file after a confirmed successful swap. If the simulation fails, it will not submit the transaction.

## Important consistency caveat

The SDK convenience quote path makes separate RPC reads for the pool, extension, tick arrays, mints and Clock. The reported starting slot is not proof that all quote inputs came from one shared slot. The HFT adapter must capture a context-bearing immutable account bundle and compare its quote against this SDK reference.

## Artifacts

- Raw result: `DEVNET-DLMM-PRO-SMOKE-RESULT.json`
- Reproducible runner: `devnet-dlmmpro-smoke.mjs`
- Source pin: `MeteoraAg/dlmm-pro-sdk@908b1d8c46c26b86b0b42ad3ce2a6db787a238a8`
