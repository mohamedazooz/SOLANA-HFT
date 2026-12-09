# Official `docs.meteora.ag` — classic DLMM (`lb_clmm`) pages

Index from `https://docs.meteora.ag/llms.txt` fetched **2026-12-08**.
Class: `VERIFIED_IN_DOCUMENTATION` (URLs only; page bodies not all stored).

**Do not use DLMM Pro** rows for `lb_clmm` math. Pro pages are listed only so agents
avoid mixing programs.

## Product math and behavior (lb_clmm)

| Page | Topic |
| --- | --- |
| [What is DLMM?](https://docs.meteora.ag/core-products/dlmm/what-is-dlmm.md) | Bins, modes, launch |
| [DLMM Formulas](https://docs.meteora.ag/core-products/dlmm/formulas.md) | Bin price, fees, swaps, composition fee narrative |
| [Collect Fee Mode](https://docs.meteora.ag/core-products/dlmm/collect-fee-mode.md) | InputOnly vs OnlyY |
| [Token 2022 Support](https://docs.meteora.ag/core-products/dlmm/token-2022-support.md) | Extensions, badge |
| [Limit Order](https://docs.meteora.ag/core-products/dlmm/limit-order.md) | Limit-order bins |
| [Dynamic Positions](https://docs.meteora.ag/core-products/dlmm/dynamic-positions.md) | Position layout |
| [Liquidity Mining](https://docs.meteora.ag/core-products/dlmm/liquidity-mining.md) | Rewards |
| [Strategies and Use Cases](https://docs.meteora.ag/core-products/dlmm/strategies-and-use-cases.md) | LP shapes |

## Developer guide (code-oriented)

| Page | Typical code content |
| --- | --- |
| [DLMM Developer Guide](https://docs.meteora.ag/developer-guides/dlmm/index.md) | Overview, links |
| [Program Accounts](https://docs.meteora.ag/developer-guides/dlmm/program/accounts.md) | Layouts, PDAs |
| [Program Instructions](https://docs.meteora.ag/developer-guides/dlmm/program/instructions.md) | Swap / liquidity ix |
| [Program Events](https://docs.meteora.ag/developer-guides/dlmm/program/events.md) | Event decoding |
| [Program Errors](https://docs.meteora.ag/developer-guides/dlmm/program/errors.md) | Error codes |
| [TS SDK Getting Started](https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/getting-started.md) | TypeScript install, quote |
| [TS SDK Examples](https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/examples.md) | Swap / liquidity scripts |
| [TS SDK Reference](https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/reference.md) | API surface |
| [Rust Integration Library](https://docs.meteora.ag/developer-guides/dlmm/rust-integration/library.md) | `commons` usage |
| [Rust Integration CPI](https://docs.meteora.ag/developer-guides/dlmm/rust-integration/cpi.md) | On-chain CPI |
| [Data API Overview](https://docs.meteora.ag/developer-guides/dlmm/api-reference/overview.md) | Off-chain pool index |
| [Changelog](https://docs.meteora.ag/developer-guides/dlmm/changelog.md) | Version breaks |

## SDK repository (same pin as workspace)

| Location | Role |
| --- | --- |
| `https://github.com/MeteoraAg/dlmm-sdk` @ `1532e54` | `commons`, `ts-client`, `idls/dlmm.json`, CLI, market-making examples |

When a doc page and `commons` disagree, record the conflict in
[`OPEN_QUESTIONS.md`](OPEN_QUESTIONS.md) and trust the pin for execution.

## Offline mirror (this repo)

Fetched code fences and full-page snapshots:
[`archives/README.md`](archives/README.md) and [`archives/MANIFEST.md`](archives/MANIFEST.md).

Refresh:

```bash
python docs/knowledge/protocols/meteora-dlmm/archives/scripts/fetch_doc_code_blocks.py
```

## DLMM Pro (do not use for `arb-meteora-dlmm`)

Pages under `core-products/dlmm-pro/` and `developer-guides/dlmm-pro/` describe a
**different** program (ticks, not bin step ladder).