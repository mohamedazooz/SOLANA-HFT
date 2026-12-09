---
name: meteora-dlmm-knowledge
description: >-
  Require the Meteora DLMM knowledge base before any DLMM, lb_clmm, LbPair,
  bin-array, or arb-meteora-dlmm work in SOLANA-HFT. Use when the user or the
  code mentions Meteora DLMM math, quotes, bins, dynamic fees, PDAs, or swap
  instructions. Pair with meteora-dlmm-engineering for the implementation gate.
---

# Meteora DLMM knowledge

Read the protocol knowledge base before advising on or editing DLMM behavior. Dysnix and RPC Fast notes are infrastructure commentary. They are not bin math.

## Before any DLMM change or answer

1. Read `docs/knowledge/protocols/meteora-dlmm/README.md`.
2. Read the topic page for the task (`01` through `08`). For code, also read `SDK_SOURCE_INDEX.md` and `REPO_CODE_INDEX.md` in that folder.
3. Follow `.cursor/skills/meteora-dlmm-engineering/SKILL.md` for the pinned `commons` revision, reject rules, and crate boundaries.

## Boundaries

- Program is classic DLMM `lb_clmm` (bin steps). Not DLMM Pro. Not DAMM v2.
- The Meteora adapter owns decode, PDA, quote, and swap instruction logic. Protocol crates do not own HTTP or WebSocket clients.
- Do not reimplement DEX math outside the pinned `commons` crate.
- Missing state, unknown fee inputs, or unsupported token extensions means reject.
- A Dysnix article that names Meteora as a venue does not authorize a formula change. Pool math stays in the protocol knowledge base and in `docs/meteora/`.
- Do not enable live submission or use production keys as part of this work.

## After something new is verified

Update the knowledge-base page, `SOURCE_REGISTRY.md`, and the code indexes if paths changed. Log unresolved on-chain parity in `OPEN_QUESTIONS.md`.
