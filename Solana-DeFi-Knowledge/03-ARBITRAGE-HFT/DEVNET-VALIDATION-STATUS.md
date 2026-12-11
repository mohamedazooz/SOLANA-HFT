# Devnet Validation Status

**Date:** 2026-12-10  
**Cluster:** Solana Devnet  
**RPC endpoint:** `https://api.devnet.solana.com` (public endpoint; no private key or RPC token used)

## Read-only checks completed

A live `getSlot` request succeeded and returned confirmed slot `531671565` at the time of this check.

A live `getAccountInfo` check confirmed all four program IDs below exist, are executable, and are owned by the upgradeable BPF loader:

| Program | Address | Exists | Executable |
|---|---|---:|---:|
| Meteora DLMM Pro | `dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n` | Yes | Yes |
| Meteora access registry | `regUFehW9oycnaV2auYyfqyYjKG1W1uLNT7rtUeemQr` | Yes | Yes |
| Meteora DAMM v1 | `Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB` | Yes | Yes |
| Kamino KLend | `KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD` | Yes | Yes |

A live `getProgramAccounts` request filtered by the DLMM Pro `Pool` discriminator (`hQrXeCntzbV`) returned **249 matching pool accounts** at the time of the request.

Sample discovered Devnet pool addresses:
- `14dugAq7TcLCLpbbcPUQGHbfMtKFXAxL8aDRSnQqKs3J`
- `87QzbXsZxvHs9XWt5wrx91fHno1pcRp6Wfe7LZjA8bb`
- `EMY1HwpWnsBXQU56Yy1p6gH6CuUzPQD7DUJLtwSdNNE`
- `FQfpW9jSZkg8sN3dbZJhHAVL8EE7Ax2GtszTkGgkgXT`
- `M4MfuEQEUiBXcSrJ9N3f1wGbghbD7irgZjYe4rLDof4`

These are discovery results only; pool activity, liquidity, mint decimals, tick-array coverage and activation rules have not yet been validated.

## Not yet completed

- Decode candidate pool accounts and identify a pool with usable active liquidity.
- Fetch its tick arrays, bitmap extension (if present), mint data and Clock.
- Produce a quote from the exact pinned SDK/Rust commons and record the account context slot.
- Build the exact swap transaction and run Devnet simulation.
- Execute a Devnet swap and reconcile pre/post token balances.

## Wallet and funding boundary

No user wallet, funded test account, or private RPC endpoint was provided in the earlier project context. The checks above were read-only and did not create a keypair, request an airdrop, sign a transaction or submit a transaction.

The user has requested Devnet validation, so the next test can use a newly generated disposable Devnet-only keypair, but it must never reuse a production wallet or persist private key material in this knowledge base. If the faucet cannot fund it, stop before transaction submission.

## SDK consistency warning

The official DLMM Pro TypeScript convenience quote method reads pool, bitmap extension, tick arrays, mints and Clock through separate RPC calls. It does not prove that all those reads share one context slot. For HFT-grade validation, capture a context-bearing immutable account bundle and quote from that exact snapshot. The convenience SDK quote is still useful as a differential reference, not as proof of a same-slot snapshot.


## DLMM Pro Devnet quote smoke test — 2026-12-10
- SDK `@meteora-ag/dlmm-pro-sdk 0.1.4` at commit `908b1d8c46c26b86b0b42ad3ce2a6db787a238a8` successfully decoded and quoted Devnet pool `14dugAq7TcLCLpbbcPUQGHbfMtKFXAxL8aDRSnQqKs3J`.
- Direction: 0.001 WSOL → EVY9; consumed input 1,000,000 lamports; amountLeft 0; gross/net output 849,179,579 raw EVY9 units (6 decimals); transfer fees 0; MM fee 8,000; protocol fee 2,000; one tick array; bitmap extension not required.
- The SDK quote succeeded, but its separate RPC reads do not prove one shared slot.
- The script attempted the public Devnet airdrop and received RPC error 410 (faucet closed). No transaction simulation or signed swap execution was attempted.
- See [Devnet quote report](DEVNET-DLMM-PRO-QUOTE-REPORT.md), raw JSON and reusable runner in this folder.


## Disposable Devnet signer prepared for final transaction test
- Public key: `J13x2a6EBEpoBpYbcQkwWWoEd1vWp953xutAXXdKVAWW`.
- Required funding: at least `0.2 SOL` on **Devnet only** (0.5 SOL recommended to cover ATA rent, wrapping and fees).
- The keypair file is stored outside this knowledge base under the Windows user's local Temp directory and its ACL grants full access only to the local account. It is not included in Git, docs, logs or result JSON. The private key was not sent to chat.
- The public Devnet RPC's built-in airdrop endpoint returned HTTP 410, so the wallet currently needs faucet funding from https://faucet.solana.com.
- After a confirmed successful swap, the test runner deletes the disposable keypair file. If the test cannot proceed, the file remains local for the user to decide whether to retry or delete.


## Follow-up recheck — 2026-12-11
- Rechecked the disposable signer public key with Devnet `getBalance` at confirmed commitment: context slot `531688787`, balance `0` lamports (`0 SOL`). No transaction was simulated or submitted.
- The local shell did not have `DEVNET_TEST_KEYPAIR` configured. The runner was hardened to fail closed when this variable is absent or points to a missing file; it no longer silently generates a new ephemeral signer that would not match the documented/funded wallet.
- `node --check devnet-dlmmpro-smoke.mjs` passed after this change.
- Remaining gate: restore/provide the disposable Devnet keypair file through the local environment variable, fund the matching public key with Devnet SOL only, then rerun quote → signed simulation → conditional submission → post-swap balance reconciliation. No Mainnet key or funds are needed or permitted for this test.
