# Meteora DLMM — official docs code archive

Offline extract of **fenced code blocks** from `docs.meteora.ag` pages for classic
`lb_clmm` only. Narrative text stays on the live site; math narratives are in
KB pages `02`–`04`.

## Layout

| Path | Purpose |
| --- | --- |
| [`MANIFEST.md`](MANIFEST.md) | **17** lb_clmm source URLs (developer + program + product) |
| [`fetched/`](fetched/) | **34** files: per page `*.codes.md` + `*.snapshot.md` |
| [`scripts/fetch_doc_code_blocks.py`](scripts/fetch_doc_code_blocks.py) | Regenerate `fetched/` |

Program reference pages (`instructions`, `errors`, `events`, `accounts`) are mostly
tables — use the `*.snapshot.md` files offline.

## Regenerate

```bash
python docs/knowledge/protocols/meteora-dlmm/archives/scripts/fetch_doc_code_blocks.py
```

Requires network. Does not commit secrets. Respects upstream Mintlify hosting.

## Evidence

Class: `VERIFIED_IN_DOCUMENTATION` at fetch time. If the live page changes, re-run
the script and diff `fetched/`. Executable parity for this repo still follows pinned
`commons` (see [`../SDK_SOURCE_INDEX.md`](../SDK_SOURCE_INDEX.md)).

## Not archived here

- DLMM Pro pages (`dlmm-pro/`)
- Full page prose (only code fences)
- Entire `dlmm-sdk` repository (indexed in [`../SDK_SOURCE_INDEX.md`](../SDK_SOURCE_INDEX.md))