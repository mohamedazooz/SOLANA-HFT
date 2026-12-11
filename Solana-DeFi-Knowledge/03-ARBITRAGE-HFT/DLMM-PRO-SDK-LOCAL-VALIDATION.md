# DLMM Pro SDK Local Validation Report

**Source:** `MeteoraAg/dlmm-pro-sdk@908b1d8c46c26b86b0b42ad3ce2a6db787a238a8`

## Completed checks

| Check | Result | Notes |
|---|---|---|
| Exact Git commit checkout | PASS | Commit SHA verified |
| `pnpm install --frozen-lockfile` | PASS | Windows dependency installation completed |
| `pnpm exec tsc --noEmit` | PASS | TypeScript typecheck clean |
| Vitest full suite on Windows | PARTIAL | 46 tests passed; 17 suites could not load the unavailable Windows LiteSVM native package |
| Rust `cargo test -p dlmm-pro-commons` | PASS | 29 unit + 14 LiteSVM on-chain tests = 43 passed, 0 failed |
| Devnet quote smoke | PASS | 0.001 WSOL → 849.179579 EVY9, full input consumed |
| Devnet simulation | BLOCKED | Faucet endpoint returned HTTP 410; disposable signer needs Devnet SOL |
| Devnet signed execution | PENDING | Requires the disposable wallet to be funded and simulation to pass |

## TypeScript test environment issue

The full Vitest run reported 17 failed suites because the SDK's LiteSVM dependency could not load:
- Missing module: `litesvm-win32-x64-msvc`.
- An npm registry lookup for that exact package returned HTTP 404.
- This is a platform/package availability issue, not a failing test assertion in those suites.

WSL2 Ubuntu 24.04 is available and a Linux Node runtime was provisioned, but fetching the Linux native npm dependencies timed out. The Rust LiteSVM integration suite was run successfully on Windows instead, covering the on-chain quote comparison cases below.

## Rust LiteSVM test coverage

Pinned crate: `dlmm-pro-commons 0.1.1`.

- 29 unit tests passed.
- 14 on-chain LiteSVM tests passed.
- Quote parity covered both swap directions, bitmap extension, cross-tick-array traversal, dynamic-fee regimes, fee-on-input, limit orders, Token-2022 transfer fees, time activation, partial-fill rejection and referral/partner fee splits.
- Full test names and command are recorded in `DLMM-PRO-RUST-TEST-RESULTS.md`.

The first successful Rust test run used installed stable Rust `1.100.0`. The repository pins `1.94.0`; a second exact-toolchain run is pending installation.

## Devnet scope

The quote was obtained from real Devnet account data using the pinned TypeScript SDK. The SDK convenience method reads pool, bitmap extension, tick arrays, mints and Clock through separate RPC operations; this does not prove one shared slot. The SOLANA-HFT implementation must still quote from a context-bearing immutable account snapshot.

No signed Devnet swap was submitted. The disposable wallet is:
`J13x2a6EBEpoBpYbcQkwWWoEd1vWp953xutAXXdKVAWW`

It needs at least 0.2 SOL on Devnet (0.5 SOL recommended) from https://faucet.solana.com. The private key is stored only in the local user's Temp directory with a restrictive ACL and is not included in this knowledge base.
