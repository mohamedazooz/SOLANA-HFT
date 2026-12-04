# SDK Landscape, Best Practices & Reference Projects (2026-12)

Research date: **2026-12-04**. Companion to `source-register.md` and
`15-execution-best-practices.md`. This document records the current SDK
versions for the protocols this engine trades (Meteora DLMM, Raydium
CLMM/CPMM, Kamino kLend), the versions this workspace currently pins, the
resulting drift, the open-source projects worth studying, and the best
practices that matter for atomic Solana arbitrage.

Version numbers below were read live from the npm registry, crates.io and the
GitHub API on 2026-12-04. Re-run `.github/workflows/sdk-audit.yml` (or
`node .github/scripts/sdk_audit.mjs`) to refresh them.

## 1. Protocol SDKs — current vs. pinned

### Meteora DLMM (bin-based CLMM)
| SDK | Ecosystem | Latest (2026-12-04) | Repo | License |
| --- | --- | --- | --- | --- |
| `@meteora-ag/dlmm` | TypeScript | **1.9.14** | MeteoraAg/dlmm-sdk | ISC |
| `commons` (Rust) | Rust (git) | `main` @ `1532e540` | MeteoraAg/dlmm-sdk | — |

- **Pinned:** `commons = { git = "https://github.com/MeteoraAg/dlmm-sdk", rev = "1532e540…" }`
- **Status:** ✅ **latest** — the pinned rev *is* the current `main` HEAD.
- Note: the on-chain DLMM program source is **not** public in the developer
  guide; `commons` is the authoritative off-chain decode/quote/PDA helper.
  Keep the pin and re-verify against the deployed program/IDL.

### Meteora DAMM v2 (cp-amm) and DAMM v1 (dynamic-amm)
| SDK | Ecosystem | Latest | Repo | License |
| --- | --- | --- | --- | --- |
| `@meteora-ag/cp-amm-sdk` (DAMM v2) | TypeScript | **1.5.1** | MeteoraAg/damm-v2-sdk | MIT |
| `@meteora-ag/dynamic-amm-sdk` (DAMM v1) | TypeScript | **2.0.0** | MeteoraAg/dynamic-amm-sdk | MIT |

- This repo ports DAMM v2 curve/fee math directly into `arb-damm-v2` (no
  runtime dep). Use `@meteora-ag/cp-amm-sdk` as the **parity reference**.
- DAMM v1 and v2 are **not interchangeable** — never mix their account layouts.

### Raydium CLMM (AMM v3) and CPMM (cp-swap)
| SDK | Ecosystem | Latest | Repo | License |
| --- | --- | --- | --- | --- |
| `@raydium-io/raydium-sdk-v2` | TypeScript | **0.2.87-alpha** | raydium-io/raydium-sdk-V2 | GPL-3.0 |
| `raydium-clmm` (program) | Rust/Anchor | active | raydium-io/raydium-clmm | Apache-2.0 |
| `raydium-cp-swap` (program) | Rust/Anchor | active | raydium-io/raydium-cp-swap | Apache-2.0 |

- This repo ports CLMM/CPMM curve + dynamic-fee math into `arb-raydium`.
- **GPL-3.0** on the TS SDK and **Apache-2.0** on the on-chain programs: keep
  the port clean-room / attribution-aware; do not vendor GPL source into MIT
  crates. Use the program repos (Apache-2.0) as the math source of truth.
- `0.2.87-alpha` is the `latest` dist-tag — treat alpha as the moving parity
  target, not a stable API.

### Kamino kLend (flash loans)
| SDK | Ecosystem | Latest | Repo | License |
| --- | --- | --- | --- | --- |
| `klend-interface` (Rust) | Rust (git) | `master` @ `c3258aa` | Kamino-Finance/klend | custom (NOASSERTION) |
| `@kamino-finance/klend-sdk` | TypeScript | **14.0.1** | Kamino-Finance/klend-sdk | MIT |

- **Pinned:** `klend-interface = { git = "https://github.com/Kamino-Finance/klend", rev = "686913ee…" }`
- **Status:** ⚠️ **behind** — upstream `master` HEAD is `c3258aa…`; the pin is
  `686913ee…`. **Action:** bump the `rev` (and re-run the workspace tests) to
  track the latest reserve/fee/instruction semantics. This is the one enforced
  "latest SDK" check in `sdk-audit.yml`.

## 2. Supporting Solana / SPL crates — current vs. pinned

| Crate | Pinned (workspace) | Latest stable | Note |
| --- | --- | --- | --- |
| `solana-sdk` | 2.1 | **5.0.0** | repo intentionally on the 2.x line |
| `solana-client` | 2.1 | **4.4.2** | 2.x line |
| `solana-pubkey` | 2.1 | **4.4.0** | 2.x line |
| `solana-message` | 4.6.0 | **6.0.0** | v1 (SIMD-0385) boundary |
| `solana-transaction` | 4.3.0 | **6.0.0** | v1 boundary |
| `solana-instruction` | 2.1 / 3.5.1 | **4.0.0** | mixed lines |
| `solana-system-interface` | 1 | **3.3.0** | |
| `solana-account-decoder-client-types` | 2.3 | **4.4.2** | |
| `solana-secp256r1-program` | 2.2 | **3.0.0** | vendored OpenSSL build |
| `spl-token` | 7 | **9.0.0** | |
| `spl-token-2022` | 6 | **12.0.0** | Token-2022 extensions |
| `anchor-lang` | 0.31 | **1.2.2** (2.0.0-rc.4) | |
| `fixed` | 1 | 1.31.0 | ✅ current |
| `bytemuck` | 1 | 1.25.2 | ✅ current |

**Policy:** the 2.x/4.x split is deliberate (upstream protocol SDKs still
require the 2.x line; the v1 seal is confined to `arb-tx`). Do **not** bump the
Solana major lines casually — that is a cross-cutting migration. The audit
reports this as drift (⚠️) but only *enforces* the git-pin check.

## 3. Reference TypeScript SDKs (parity only, not compiled here)

| SDK | Latest | Use |
| --- | --- | --- |
| `@meteora-ag/dlmm` | 1.9.14 | DLMM quote/instruction parity vectors |
| `@meteora-ag/cp-amm-sdk` | 1.5.1 | DAMM v2 swap/fee parity |
| `@meteora-ag/dynamic-amm-sdk` | 2.0.0 | DAMM v1 reference |
| `@raydium-io/raydium-sdk-v2` | 0.2.87-alpha | CLMM/CPMM quote parity |
| `@kamino-finance/klend-sdk` | 14.0.1 | kLend borrow/repay account model |
| `@solana/kit` | 8.6.0 | modern JS RPC/transaction client |
| `@solana/web3.js` | 3.2.1 | legacy JS client |
| `jito-ts` | 4.2.1 | Jito bundle send (tip accounts, `sendBundle`) |

## 4. Best open-source projects to study

Star counts / last-push from the GitHub API on 2026-12-04.

### Validators, RPC & clients
- **anza-xyz/agave** (~2.0k★, Apache-2.0) — the validator + RPC client; source
  of truth for transaction pipeline, fees and landing.
- **solana-foundation/solana-web3.js** (~2.8k★, MIT) — JS client.
- **anza-xyz/kit** (~0.7k★, MIT) — modern JS SDK (`@solana/kit`).

### MEV / submission
- **jito-foundation/jito-solana** (~0.8k★, Apache-2.0) — MEV client, bundles,
  tip/DBI semantics.
- **jito-labs/bam-dbi** (Apache-2.0) — Direct Bundle Ingest reference client
  (version detection, 1,232 / 4,096 limits, `x-jito-auth`).

### Streaming / low latency
- **rpcpool/yellowstone-grpc** (~1.0k★, **AGPL-3.0**) — Geyser gRPC streaming.
  AGPL: use as a separate service/process, do not link into MIT crates.

### Framework & tokens
- **coral-xyz/anchor** (~5.2k★, Apache-2.0) — program framework (IDL/ CPI).
- **solana-program/token**, **solana-program/token-2022** (Apache-2.0) — SPL
  token + Token-2022 extension handling.

### DEX protocol SDKs (the ones this engine wraps)
- Meteora: **dlmm-sdk**, **damm-v2-sdk**, **dynamic-amm-sdk**.
- Raydium: **raydium-sdk-V2**, **raydium-clmm**, **raydium-cp-swap**.
- Kamino: **klend**, **klend-sdk**.
- Orca **whirlpool-sdk** is **archived** (2022) — do not depend on it.

## 5. Best practices for atomic Solana arbitrage (mapped to this repo)

1. **Integer / fixed-point only** in financial paths — no `f32`/`f64`.
   (`AGENTS.md` §8; `arb-math`.) ✅
2. **Pin and verify** program ID, IDL and SDK commit; reject on mismatch.
   (`source-register.md` pin record.) ✅ via pinned git revs.
3. **Simulate the final compiled transaction**; a quote simulation is not a
   landing guarantee. ✅ (`arb-executor` simulation-first.)
4. **Priority fee is per compute unit** (`getRecentPrioritizationFees`,
   account-scoped), converted to a v1 lamport total with a hard cap. ✅
5. **Jito bundles:** the tip decides the auction; enforce the 1,000-lamport
   floor; use a fresh blockhash. ✅ (`docs/15`.)
6. **Transaction v1 (SIMD-0385):** no Address Lookup Tables, 4,096-byte
   envelope, v1 compute-budget config. ✅ (`arb-tx`.)
7. **Reconnect + reconcile:** WS is not a replayable log; after reconnect,
   rebuild the account set from confirmed HTTP and fail closed on uncertainty.
   ✅ (`arb-state`, `data_feed.rs`.)
8. **Zero-copy account decode** with `bytemuck`/`zerocopy` and strict
   owner/discriminator/layout/version checks. ✅ (`arb-meteora-dlmm`,
   `arb-raydium`, `arb-kamino-klend`.)
9. **Finalized reconciliation** of realized PnL (token deltas + fees + tips),
   idempotent by signature. ✅ (`docs/19`.)
10. **Dedicated RPC + rate-limit awareness**, retry on slot drift, coherent
    multi-batch snapshots (identical context slots). ✅ (PR #20/#21 scanner.)

## 6. Recommended actions

1. **Bump `klend-interface`** to `c3258aa…` (only enforced drift) and re-run
   `cargo test --workspace --locked`.
2. Keep the **Solana 2.x + 4.x** split; treat 5.x/6.x as a planned migration,
   not a casual bump.
3. Keep **`commons` at `1532e540`** (already latest) and re-verify the DLMM
   program/IDL pin each release.
4. Use **@meteora-ag/cp-amm-sdk** and **@raydium-io/raydium-sdk-v2** as the
   parity oracles for the ported DAMM v2 / CLMM / CPMM math (add quote-parity
   vectors before release).
5. Let **`.github/workflows/sdk-audit.yml`** run weekly to catch upstream SDK
   releases; flip `enforce` on once the Kamino pin is current.