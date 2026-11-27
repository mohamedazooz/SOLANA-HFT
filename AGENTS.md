# Mandatory Agent Instructions

1. Read the root README, relevant architecture docs and your crate README before coding.
2. Work only in assigned paths. Do not edit another agent's crate without explicit handoff.
3. Shared interfaces require Architecture Owner approval and an ADR.
4. Protocol crates never own RPC, WebSocket or Yellowstone clients.
5. Meteora adapter owns Meteora-specific decode, PDA, bin traversal, quote and swap instruction logic only.
6. Kamino adapter owns Kamino reserve, flash-borrow/repay and fee semantics only.
7. Quote engine does not reimplement DEX math. Optimizer does not build instructions. Executor does not calculate quotes.
8. Use checked integer/fixed-point math; no `f32`/`f64` in execution decisions.
9. Validate account owner, discriminator, layout/version, PDA relationships and token program.
10. Missing state, unsupported extensions, unknown fee inputs or quote mismatch means reject.
11. Never enable live submission, use production keys, or change production infrastructure without explicit human approval.
12. Run `cargo fmt --all -- --check`, targeted tests, `cargo test --workspace`, and `cargo clippy --workspace --all-targets -- -D warnings` where applicable.
13. Every task report lists changed files, commands/results, test evidence, risks and unresolved questions.
