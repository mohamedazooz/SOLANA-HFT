# Archive manifest

Classic **lb_clmm** pages only. Each slug produces:

- `fetched/<slug>.codes.md` — fenced code blocks
- `fetched/<slug>.snapshot.md` — full page markdown from Mintlify

| Slug | Source URL |
| --- | --- |
| `developer-guide-index` | https://docs.meteora.ag/developer-guides/dlmm/index.md |
| `changelog` | https://docs.meteora.ag/developer-guides/dlmm/changelog.md |
| `rust-integration-library` | https://docs.meteora.ag/developer-guides/dlmm/rust-integration/library.md |
| `rust-integration-cpi` | https://docs.meteora.ag/developer-guides/dlmm/rust-integration/cpi.md |
| `typescript-getting-started` | https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/getting-started.md |
| `typescript-examples` | https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/examples.md |
| `typescript-sdk-reference` | https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/reference.md |
| `program-accounts` | https://docs.meteora.ag/developer-guides/dlmm/program/accounts.md |
| `program-instructions` | https://docs.meteora.ag/developer-guides/dlmm/program/instructions.md |
| `program-events` | https://docs.meteora.ag/developer-guides/dlmm/program/events.md |
| `program-errors` | https://docs.meteora.ag/developer-guides/dlmm/program/errors.md |
| `core-what-is-dlmm` | https://docs.meteora.ag/core-products/dlmm/what-is-dlmm.md |
| `core-formulas` | https://docs.meteora.ag/core-products/dlmm/formulas.md |
| `core-collect-fee-mode` | https://docs.meteora.ag/core-products/dlmm/collect-fee-mode.md |
| `core-token-2022` | https://docs.meteora.ag/core-products/dlmm/token-2022-support.md |
| `core-limit-order` | https://docs.meteora.ag/core-products/dlmm/limit-order.md |
| `core-dynamic-positions` | https://docs.meteora.ag/core-products/dlmm/dynamic-positions.md |

Refresh:

```bash
python docs/knowledge/protocols/meteora-dlmm/archives/scripts/fetch_doc_code_blocks.py
```

Last run: see `Fetched:` header in each file under `fetched/`.