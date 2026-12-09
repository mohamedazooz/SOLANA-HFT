# Meteora DLMM — reference pointers

Read only the sections you need. Canonical math stays in the KB topic pages.

## Knowledge base root

`docs/knowledge/protocols/meteora-dlmm/README.md`

## Indexes (code “scrape” / inventory)

| File | Use when |
| --- | --- |
| `SDK_SOURCE_INDEX.md` | Tracing quotes, fees, PDAs in pinned `commons` |
| `REPO_CODE_INDEX.md` | Finding adapter, tests, bot wiring |
| `OFFICIAL_DOCS_PAGES.md` | Official site pages and TS examples |
| `archives/fetched/` | Offline site code blocks and snapshots (regenerate via `archives/scripts/fetch_doc_code_blocks.py`) |

## Pinned SDK on disk

Cargo git cache:

`dlmm-sdk-b7e0ae9abf17c113/1532e54/commons/src/`

Rev: `1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1`

## Topic pages by task

| Task | Page |
| --- | --- |
| Accounts / PDAs | `01-accounts-and-pdas.md` |
| Bin price / liquidity | `02-bin-price-and-liquidity.md` |
| Swap walk | `03-swap-algorithm.md` |
| Dynamic fees | `04-dynamic-fees.md` |
| Token-2022 | `05-token-2022.md` |
| Tests / integers | `06-numerical-validation.md` |
| Arbitrage | `07-arbitrage-mathematics.md` |
| Gaps | `IMPLEMENTATION_GAP_ANALYSIS.md` |

## Updating the KB

When you verify a new fact from SDK or docs:

1. Add evidence class + source in the relevant topic page.
2. Append the source to `SOURCE_REGISTRY.md`.
3. If you add a new repo or SDK path, update `REPO_CODE_INDEX.md` or `SDK_SOURCE_INDEX.md`.
4. Open items go in `OPEN_QUESTIONS.md` — do not silently guess.