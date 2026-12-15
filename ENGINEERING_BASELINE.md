# Engineering Baseline — Phase Zero

Recorded: 2026-12-14 (this session). Every entry below was verified against the actual
repository and toolchain output in this session, not copied from prior documents.

## Git baseline

| Item | Value |
|------|-------|
| Remote `origin/main` HEAD | `1c11b8136677541cf9f5b2406c39ad287b031655` |
| Local HEAD at session start | `1c11b813` (identical, working tree clean) |
| Branches | `main` (local + remote) plus three `vibe/*` remotes from earlier sessions |
| Open PRs | #64 (`vibe/phase2-quant-audit-mainnet-readiness-0f3a8c`, real-adapter 3-hop tip convergence fixture, touches `crates/arb-strategy/tests/composition.rs` only) and #65 (`vibe/mainnet-readiness-doc-0f3a8c`, MAINNET_READINESS evidence ledger + perf docs/bench example) |
| Last commit | `Phase-Zero re-verification: fresh audit of direct-to-main commits + verified baseline deliverables (#63)` |

The prior baseline recorded `9dc6ceb` with no open PRs; that is stale. `1c11b813` (#63)
supersedes it. PR #64 and #65 remain open and were reviewed: this session's work avoids
their files and does not duplicate their content.

## Toolchain

| Item | Value |
|------|-------|
| rustc / cargo | 1.100.1 (stable channel, per `rust-toolchain.toml`) |
| Workspace | 16 members (15 crates + `apps/bot`), resolver 2 |
| Solana SDK line | 2.x pinned upstream; 4.x line (`solana-message-4`, `solana-transaction-4`) confined to `arb-tx` for Transaction V1 (SIMD-0385) |
| Pinned protocol sources | Meteora `commons` @ `1532e540`, Kamino `klend-interface` @ `686913ee` (git revs) |
| Vendored patch | `solana-pubsub-client` (u64::MAX rentEpoch sentinel workaround for JS-backed RPC providers) |

## Baseline verification (executed in this session)

| Check | Command | Result |
|-------|---------|--------|
| Compile | `cargo check --workspace --all-targets` | EXIT=0, **0 warnings** |
| Format | `cargo fmt --all -- --check` | clean |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` | EXIT=0 (re-run on final tree) |
| Tests | `cargo test --workspace` | **627 passed, 0 failed** (unit + integration + doc tests; 626 pre-existing + 1 new regression test) |
| Optional feature | `cargo check -p bot --features geyser` | EXIT=0 (Yellowstone pinned `v9.0.1+solana.2.3.8`) |
| CI on `main` | `gh run list` (Rust CI, DLMM Quote Tests, Transaction Compatibility, Arbitrage Economics, Security Audit) | all `success` on `1c11b813` |

### Sandbox environment note

This sandbox has no system OpenSSL dev headers and no root access. The
`solana-secp256r1-program` dependency (via `solana-sdk` → `anchor-client` →
Meteora `commons`) hard-requires `openssl-sys` on non-wasm/non-solana targets.
Resolution used here (no repo changes): a local `OPENSSL_DIR` assembled from
Node's bundled OpenSSL 3.5.10 headers + symlinks to the system
`libssl.so.3`/`libcrypto.so.3` (versions match exactly at 3.5.10). The repo's
existing `windows-openssl-vendored` feature is `cfg(windows)`-gated and cannot
apply on Linux; Linux CI with system OpenSSL remains authoritative.

## Code volume (src only, verified)

| Crate | LOC |
|-------|-----|
| arb-types | 549 |
| arb-errors | 268 |
| arb-math | 529 |
| arb-config | 4,060 |
| arb-provider | 929 |
| arb-ingestion | 1,947 |
| arb-state | 850 |
| arb-protocol-interface | 879 |
| arb-meteora-dlmm | 1,457 |
| arb-damm-v2 | 2,956 |
| arb-raydium | 7,143 |
| arb-kamino-klend | 674 |
| arb-strategy | 7,822 |
| arb-tx | 2,441 |
| arb-executor | 5,290 |
| apps/bot | 16,722 |
| **Total** | **~54.5k** |

## Verification infrastructure already in place (verified by inspection)

- `arb-math`: 256-bit `mul_div_floor/ceil`, SF60 fixed point, KLend `Fraction`
  bit-exact semantics, cross-checked against the real `fixed` crate
  (`tests/fixed_semantics.rs`), U256 oracle tests.
- Differential/fixture tests: `arb-meteora-dlmm/tests/sdk_historical_vector.rs`,
  `live_slot_vector.rs` (against official `commons`), `arb-raydium/tests/fixtures`,
  `arb-kamino-klend` A7 loan-fee parity sweep.
- Property tests: `arb-math/proptest-regressions/`, strategy boundary sweeps.
- CI: 9 workflows including `dlmm-quote-tests.yml`,
  `transaction-compatibility.yml`, `arbitrage-economics.yml`, `devnet-smoke.yml`,
  `security.yml` (gitleaks, cargo-audit, cargo-deny).
- Devnet proof precedent: `docs/reports/DEVNET-EXECUTION-REPORT-2026-12-06.md`
  (finalized tx with reconciled +2,958,935 lamports realized PnL). See
  KNOWN_ISSUES.md V-008 for this session's independent-verification attempt and
  its explicit evidence downgrade.

## Conclusion of Phase Zero

The baseline is **buildable, fully green, and internally consistent**. The
architecture already satisfies most of the mission's canonical-pipeline
requirements (single DexAdapter quoting surface, one Bellman sizing search,
simulation-first executor, reconciliation ledger, fail-closed live-trading
policy). This session's work therefore focused on (a) fresh line-level review of
the newest unverified direct-to-main commits, (b) correction of defects found,
and (c) regeneration of the Phase-Zero deliverable set as executable evidence.


## Consolidation note (2026-12-15)

This historical baseline was recorded against commit 1c11b813 on 2026-12-14. PRs #64 and #65 referenced above have since been merged and are no longer open. The current consolidation PR carries the code and evidence changes from the remaining open PR set #66, #67, and #69–#75; see its PR description for the exact included branches and validation gates.

## Windows host-crypto follow-up (2026-12-15)

The historical Phase-Zero note above predates the analytical sizing branch.
That branch now patches `solana-secp256r1-program` 2.2.4 with the compatible
RustCrypto `p256` host verifier, removing the transitive `openssl-sys` build
from the Solana SDK/Meteora test graph. The old `windows-openssl-vendored`
feature and package dev-dependencies are removed. Verified locally:
`cargo tree --offline -e all -i openssl-sys -p arb-strategy` reports no package,
and the replacement precompile verifier suite passes 4 tests. This is a
branch-local resolution until merged; archived reports remain historical.
