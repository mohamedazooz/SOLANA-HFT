# TEST_RESULTS

All commands run in the provisioned sandbox (Rust 1.100.1, gcc 14, make,
openssl 3.5.x, libudev, protobuf, python3). Working tree clean at commit
`dfaae4e` (no source changes — see COMPLETE_AUDIT.md; the one attempted dedup
was reverted to avoid cross-crate coupling for a cosmetic gain).

## Environment setup (required, was absent)
```
rustup-init -y --default-toolchain stable -c rustfmt -c clippy
apt-get install -y build-essential g++ pkg-config libssl-dev libudev-dev \
                    protobuf-compiler python3 perl make
```

## 1. Build — PASS
```
$ cargo build --workspace
   Finished `dev` profile [unoptimized + debuginfo] target(s) in 3m 32s
```

## 2. Format — PASS
```
$ cargo fmt --all -- --check
(no output, exit 0)
```

## 3. Unit + integration tests — PASS
```
$ cargo test --workspace --all-features
... 41 test binaries ...
TOTAL: 476 passed; 0 failed; 0 ignored
EXIT=0
```
Per-binary highlights (all `0 failed`):
`arb-raydium` 75, `arb-strategy` 64, `arb-math` 45, `arb-tx` 38, `arb-executor` 34,
`arb-meteora-dlmm` 27, `bot` 23, `arb-damm-v2` 22, `arb-state` 16, `arb-kamino-klend` 14,
`arb-ingestion` 12, plus proptest / fixture / doc-test binaries.
(41 `test result:` lines, every one `ok`.)

## 4. Clippy — PASS
```
$ cargo clippy --workspace --all-targets --all-features -- -D warnings
   Finished `dev` profile [unoptimized + debuginfo] target(s) in 21.13s
CLIPPY_EXIT=0   (0 warnings, 0 errors)
```

## Gate summary
| Gate | Command | Result |
|------|---------|--------|
| Build | `cargo build --workspace` | PASS (3m32s) |
| Format | `cargo fmt --all -- --check` | PASS |
| Tests | `cargo test --workspace --all-features` | PASS (476 passed / 0 failed) |
| Clippy | `cargo clippy --workspace --all-targets --all-features -- -D warnings` | PASS (0 warnings) |

## Differential / parity tests (part of the 476)
- Raydium CPMM/CLMM official program vectors (`cpmm.rs`, `clmm.rs` tests).
- DLMM via pinned `commons::quote_exact_in` + `examples/raydium_sdk_parity.rs`,
  `scripts/compare_raydium_sdk_quotes.py`, `raydium_sdk_v2_quote.cjs`.
- Kamino fee vs real `fixed` crate (`arb-math/tests/fixed_semantics.rs`).
- U256 oracle + proptest regressions (`arb-math/tests/u256_oracle.rs`,
  `arb-math/proptest-regressions/`).

## Not run (out of sandbox scope / require live network + approval)
- Live Devnet/Mainnet integration (RPC/WS connectivity, real pool discovery).
- Mainnet canary (requires explicit operator authorization, hot wallet, risk caps).
- Performance P50/P95/P99 (bench_pipeline exists but needs a live feed for
  meaningful numbers; not fabricated here).