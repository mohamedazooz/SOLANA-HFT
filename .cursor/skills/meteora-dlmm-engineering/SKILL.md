---
name: meteora-dlmm-engineering
description: >-
  Mandatory workflow for Meteora DLMM (lb_clmm) in SOLANA-HFT: quotes, bins,
  dynamic fees, PDAs, Token-2022, swap instructions, and arb-meteora-dlmm.
  Use when the user or code mentions DLMM, Meteora DLMM, lb_clmm, LbPair,
  bin arrays, arb-meteora-dlmm, or Meteora adapter math.
---

# Meteora DLMM engineering

## Gate (do this before any DLMM change or review)

1. `AGENTS.md` rules 5, 7–10, 15.
2. `docs/knowledge/protocols/meteora-dlmm/README.md`.
3. Open the indexes in [reference.md](reference.md):
   `SDK_SOURCE_INDEX.md`, `REPO_CODE_INDEX.md`, and the topic page for your
   task (`03` swap, `04` fees, etc.).
4. Read symbols in pinned `commons` at the rev in `crates/arb-meteora-dlmm/Cargo.toml`
   — do not reimplement bin math in the adapter or strategy crates.
5. After the change: update the KB if you verified new behavior; file conflicts
   in `OPEN_QUESTIONS.md`.

Skipping the KB or SDK index is not allowed for DLMM-touched work.

## Canonical references

- KB read order: README topic list `01`–`08`, `SOURCE_REGISTRY.md`,
  `IMPLEMENTATION_GAP_ANALYSIS.md`.
- Adapter: `crates/arb-meteora-dlmm/src/lib.rs`, tests in `tests/fixtures.rs`.
- Official doc URLs: `OFFICIAL_DOCS_PAGES.md` (fetch pages when behavior is unclear).

## Boundaries

- Meteora adapter only for decode, PDA, quote, swap ix. No RPC/WebSocket in
  protocol crates.
- Not DLMM Pro, not DAMM v2 (`lb_clmm` bin ladder only).
- Checked integers only. Reject on missing state, unknown fee modes, unsupported
  mint extensions.
- `ProtocolQuote.amount_out` is net of trading and output transfer fees;
  `fee` is non-protocol share.
- No live submission or production keys as part of math work.
- Production ingestion stays WebSocket (see dysnix KB for infra only).

## When docs, site examples, and SDK disagree

Trust pinned `commons` for numbers. Record conflicts in
`OPEN_QUESTIONS.md` or the gap analysis.

## More detail

[reference.md](reference.md) — file maps and update checklist.
- A DLMM exact-in `Ok` result is not necessarily a full fill. Always require
  `commons::quote_exact_in(...).amount_left == 0` before creating a
  `ProtocolQuote` or treating the route as executable. Partial fills reject
  with a typed reason; do not silently set `consumed_input = amount_in`.
- If bin arrays are extended to find a complete fill, cap expansion explicitly
  and reject when the cap is reached. The selected remaining-account prefix
  must independently reproduce a full-consumption quote.
