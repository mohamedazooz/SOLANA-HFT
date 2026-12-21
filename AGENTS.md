# Mandatory Agent Instructions

1. Read the root README, relevant architecture docs and your crate README before coding.
2. Work only in assigned paths. Do not edit another agent's crate without explicit handoff.
3. Shared interfaces require Architecture Owner approval and an ADR.
4. Protocol crates never own HTTP RPC or WebSocket clients.
5. Meteora adapter owns Meteora-specific decode, PDA, bin traversal, quote and swap instruction logic only.
6. Kamino adapter owns Kamino reserve, flash-borrow/repay and fee semantics only.
7. Quote engine does not reimplement DEX math. Optimizer does not build instructions. Executor does not calculate quotes.
8. Use checked integer/fixed-point math; no f32/f64 in execution decisions.
9. Validate account owner, discriminator, layout/version, PDA relationships and token program.
10. Missing state, unsupported extensions, unknown fee inputs or quote mismatch means reject.
11. Never enable live submission, use production keys, or change production infrastructure without explicit human approval.
12. Run cargo fmt --all -- --check, targeted tests, cargo test --workspace, and cargo clippy --workspace --all-targets -- -D warnings where applicable.
13. Every task report lists changed files, commands/results, test evidence, risks and unresolved questions.
14. Infrastructure, RPC, WebSocket, Jito, MEV, or landing research: start at `docs/knowledge/dysnix/README.md` and the tagged catalog `docs/knowledge/dysnix/RESEARCH_INDEX.md`, then read only the topic files you need. Do not copy DLMM math into those notes. Production account ingestion stays JSON-RPC WebSocket. Yellowstone, ShredStream, TxStream, and paid senders there are future options, not approved dependencies.
15. Meteora DLMM (`lb_clmm`) protocol knowledge is `docs/knowledge/protocols/meteora-dlmm/README.md` (pinned SDK notes) together with `docs/meteora/00-index.md`. **Any task that mentions or touches DLMM must read that README first**, then `SDK_SOURCE_INDEX.md`, `REPO_CODE_INDEX.md`, and the relevant topic page (`01`–`08`). Use `.cursor/skills/meteora-dlmm-engineering/SKILL.md`. Read them before changing DLMM decode, PDAs, bins, quotes, or swap instructions. DLMM Pro and DAMM v2 formulas are different programs.
16. Raydium CPMM and CLMM protocol knowledge is `docs/knowledge/protocols/raydium/README.md`. **Any task that mentions or touches Raydium must read that README first**, then the page it names for the change (fees, math, accounts, or instructions). Read it before changing Raydium decode, quotes, tick walks, or swap instructions. The in-repo full docs mirror is `main-knowledge/knowledge/raydium`. When this repo is checked out beside `solana-info`, the overlapping copy is `../solana-info/knowledge/raydium`. AMM v4, Stable AMM, the Raydium router, LaunchLab, and farms are not this adapter.
