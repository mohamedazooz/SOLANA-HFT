# GitHub Actions Workflows & CI/CD Security Controls

All workflows live in `.github/workflows/` with `permissions: contents: read` (least privilege), explicit `concurrency` cancellation, and locked dependencies (`--locked`).

## 1. Workflow Inventory
| Workflow | File | Triggers | Purpose |
|---|---|---|---|
| **Rust CI (Full)** | `.github/workflows/rust-ci.yml` | Push (`main`, `feat/**`), PR (`main`), Manual | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`, `cargo test --workspace --all-features --locked`, `cargo build --workspace --all-features --locked`, and `cargo audit`. |
| **Rust CI (Baseline)** | `.github/workflows/rust.yml` | Push (`main`, `feat/**`), PR (`main`) | Baseline workspace check/test/clippy, Gitleaks secret scan, `cargo-audit`, and `EmbarkStudios/cargo-deny-action@v2`. |
| **DLMM Quote Tests** | `.github/workflows/dlmm-quote-tests.yml` | Push (`main`, `feat/**`), PR (`main`), Manual | Dedicated math, router/depth boundaries, DLMM bin array / bitmap extension / dynamic fee / Token-2022 fixtures, and Raydium integer quote suite (`arb-math`, `arb-protocol-interface`, `arb-meteora-dlmm`, `arb-raydium`). |
| **Arbitrage Economics** | `.github/workflows/arbitrage-economics.yml` | Push (`main`, `feat/**`), PR (`main`), Manual | Kamino flash-loan math (`arb-kamino-klend`), multi-pool graph & sizer & risk gate (`arb-strategy`), double-entry realized PnL (`bot realized_pnl_ledger`), and fee reconciliation (`bot transaction_reconciliation`). |
| **Transaction Compatibility** | `.github/workflows/transaction-compatibility.yml` | Push (`main`, `feat/**`), PR (`main`), Manual | V1-only wire roundtrip, 64-inline-address and 4,096-byte limits, non-V1 rejection, CU limits (`arb-tx`), and executor CU / priority fee / Jito multi-tx bundle tests (`arb-executor`). |
| **Security Audit** | `.github/workflows/security.yml` | Push (`main`, `feat/**`), PR (`main`), Weekly Cron (`0 6 * * 1`), Manual | Full-history Gitleaks scan, `cargo audit`, `cargo-deny` (`deny.toml`), and PR dependency severity review (`actions/dependency-review-action@v4`, fail on `high`). |
| **PR Validation** | `.github/workflows/pr-validation.yml` | PR (`main`) | Rejects committed `.env*`, keypairs, `secrets/`, runtime `data/*.json`/`logs/`; runs `git diff --check`; validates all 12 required docs are non-empty; runs fmt, clippy (`--all-features`), tests, and workspace build. |
| **Devnet Smoke** | `.github/workflows/devnet-smoke.yml` | PR (path-filtered), Manual dispatch | Compiles `scan_multi`, `devnet_ws_smoke`, `raydium_sdk_parity`; stress-tests WebSocket coalescing; validates Raydium SDK V2 vs Rust parity & Devnet WS clock notifications (no mainnet or live keys). |
| **Deploy to VPS** | `.github/workflows/deploy-vps.yml` | Push (`main`), Manual dispatch | Locked fmt/clippy/test, release `bot` binary, optional SSH deploy when `VPS_DEPLOY_ENABLED=true`. |

### VPS deploy secrets (repository Settings → Secrets and variables → Actions)
| Secret / var | Required | Notes |
|---|---|---|
| `VPS_DEPLOY_ENABLED` (variable) | For SSH step | Set to `true` to run deploy after build. |
| `VPS_HOST`, `VPS_USER` | Yes | Target host and SSH user. |
| `VPS_PORT` | Optional | Defaults to `22`. |
| `VPS_APP_DIR` (variable) | Optional | Defaults to `/opt/solana-hft`. |
| `VPS_SSH_KEY` | One of key secrets | Full PEM multiline private key (`-----BEGIN … PRIVATE KEY-----`), no quotes. |
| `VPS_SSH_KEY_B64` | Alternative | Base64 of the same PEM (avoids newline issues in the UI). |

If deploy logs `error in libcrypto` or `not a valid OpenSSH private key`, re-paste the key or switch to `VPS_SSH_KEY_B64` (`base64 -w0 < deploy_key` on Linux).

## 2. Supply-Chain & Secret Policy (`deny.toml`, `.cargo/audit.toml`)
- `deny.toml` enforces crate license allowlists, `unknown-registry = "deny"`, `unknown-git = "warn"` with `allow-git` restricted strictly to `MeteoraAg/dlmm-sdk` and `Kamino-Finance/klend`.
- Transitive `RUSTSEC` advisories pinned inside `solana-sdk` 2.1 (`curve25519-dalek`, `ed25519-dalek`, `rustls`, `rustls-webpki`, etc.) are explicitly documented with upstream rationale in `deny.toml` and `.cargo/audit.toml`.
- No secrets, private RPC URLs, wallet keypairs, or Jito auth UUIDs are ever committed to repository or workflow files.
