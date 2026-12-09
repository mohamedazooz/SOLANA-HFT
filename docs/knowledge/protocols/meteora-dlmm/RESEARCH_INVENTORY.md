# Research inventory

Date: 2026-12-08. Repository: `c:\Users\azoozz\Projects\SOLANA-HFT`.

## Git

| Item | Value |
| --- | --- |
| Branch | `main` |
| HEAD | `8e40987fa074cacda5da86513a3e50f7e31c6407` |
| Remote | `https://github.com/mohamedazooz/SOLANA-HFT.git` |
| Uncommitted work | Present. Includes `crates/arb-meteora-dlmm/src/lib.rs`, bot, executor, ingestion, Kamino, config, `.env.example`, `Cargo.lock`, and untracked `apps/bot/src/yellowstone_grpc.rs`, `crates/arb-ingestion/src/channel_feed.rs`, `composite_feed.rs`, `scripts/`. Not reverted or overwritten by this research. |

Recent commits on HEAD: `8e40987` VPS deploy secrets, `971d1b0` discovery funnel audit, `444c268` websocket cycle quote/submit without operational locks.

## Workspace shape inspected

Rust workspace, edition 2021, rust-version 1.82. Members include `arb-meteora-dlmm`, `arb-math`, `arb-ingestion`, `arb-strategy`, `arb-tx`, `arb-executor`, `arb-raydium`, `arb-damm-v2`, `arb-kamino-klend`, `apps/bot`.

DLMM dependency pin (also in `arb-tx`, `arb-executor`, `arb-strategy`, `apps/bot`):

```text
commons = { git = "https://github.com/MeteoraAg/dlmm-sdk", rev = "1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1" }
```

Solana crates on the workspace 2.1/2.3 line, plus a 4.x transaction boundary in `arb-tx`. `anchor-lang = 0.31` on the DLMM adapter. `spl-token = 7`, `spl-token-2022 = 6`.

`arb-meteora-dlmm` is one library file plus `tests/fixtures.rs`. It decodes accounts, calls `commons::quote_exact_in`, and builds `Swap` or `Swap2`. It does not open RPC or WebSocket sockets.

## Meteora integration status

| Capability | Status in this tree |
| --- | --- |
| Account owner and discriminator checks | Implemented in the adapter |
| Exact-in quote | Delegated to pinned `commons::quote_exact_in` |
| Calculation audit | [`CALCULATION_METHOD_AUDIT.md`](CALCULATION_METHOD_AUDIT.md) (2026-12-08) |
| Exact-out quote | Not exposed by the adapter trait path inspected |
| Bin-array discovery | `get_bin_array_pubkeys_for_swap`, bounded by `bin_array_take_count` / `max_bin_arrays` |
| Token-2022 transfer fee | Passed through mint bytes into `commons` |
| Transfer hooks | Rejected before quote |
| Live submission | Still gated. This research did not enable it |

## What was not inspected end to end

- Full uncommitted diff outside the DLMM adapter and ingestion commitment lines.
- Live mainnet pool bytes. No RPC quote was executed, so no historical pool vector was captured.
- DLMM Pro SDK and DAMM v2 math, beyond enough to keep them out of this KB.
- `artifacts/lb_clmm.so` and any public program dump.
