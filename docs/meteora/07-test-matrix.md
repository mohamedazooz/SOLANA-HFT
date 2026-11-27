# Meteora Test Matrix

Fixtures: classic SPL pool, Token-2022 transfer-fee pool, bitmap-extension pool, multi-bin swap across arrays, variable-fee state, missing arrays, disabled pool, activation edge case and limit-order pool if supported.

For each fixture verify decode, PDA, bin selection, Rust-vs-TypeScript quote parity, account metas/instruction data and simulation where possible. Record expected fee components, output and traversed arrays. Unit tests alone do not complete the adapter.
