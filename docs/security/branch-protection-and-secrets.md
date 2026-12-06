# Branch Protection, Secrets Hygiene, and Incident Response (Phase 0 / Phase 7)

## S1 / S1b / S1c: Removed Unmanaged Agent Workflow
- `.github/workflows/antigravity-agent.yml` has been **deleted** from the repository (`contents: write`, `curl | bash`, and `ANTIGRAVITY_GOOGLE_SIGN_IN` removed).
- **Required manual GitHub UI actions**:
  1. Rotate/revoke `ANTIGRAVITY_GOOGLE_SIGN_IN`, `ANTIGRAVITY_RELAY`, and any pairing tokens in GitHub repository/environment secrets.
  2. Audit past GitHub Actions run logs for `antigravity-agent.yml` in the repository Actions tab to confirm no workflow inputs or tokens were leaked.

## S2: Branch Protection Settings for `main`
Apply via GitHub UI (`Settings -> Branches -> Add rule` for `main`) or `gh api`:

```json
{
  "required_status_checks": {
    "strict": true,
    "contexts": [
      "Format, locked workspace check, tests, and Clippy",
      "Secret Scan (gitleaks)",
      "Dependency Audit & Policy (cargo-audit, cargo-deny)"
    ]
  },
  "enforce_admins": true,
  "required_pull_request_reviews": {
    "dismiss_stale_reviews": true,
    "require_code_owner_reviews": true,
    "required_approving_review_count": 1
  },
  "restrictions": null,
  "allow_force_pushes": false,
  "allow_deletions": false
}
```
- Repository default workflow permissions must be set to **Read repository contents and packages permissions** (`contents: read`).

## S3 / S6: Automated Secret & Supply-Chain Scanning
- `.github/workflows/rust.yml` enforces `gitleaks` (`.gitleaks.toml`), `cargo-audit`, and `cargo-deny` (`deny.toml`).
- Pre-commit hook configuration is provided in `.pre-commit-config.yaml`.

## S4: Keypair & Signer Handling
- `SIGNER_BACKEND=disabled` is the default.
- `SIGNER_BACKEND=env` reads keypair material from `SIGNER_KEYPAIR_ENV` (JSON byte array or base58/hex, never written to disk by the app) so production hosts do not require plaintext `*.keypair.json` files on disk.
- `SIGNER_BACKEND=file` is rejected outright on `mainnet-beta` live `production` mode — no override flag exists (the former `ALLOW_FILE_KEYPAIR_MAINNET` escape hatch was removed). `file` remains available for devnet/local runs only; KMS/HSM external signer is the institutional target (tracked as T0.3/T0.10 in `docs/TASKS.md`).

## S5: Live-Submission & Kill-Switch Controls
- Live submission requires **all three**: `APP_MODE=canary|production`, `ENABLE_LIVE_SUBMIT=true`, and an explicit non-disabled `SIGNER_BACKEND`.
- `KILL_SWITCH_FILE` (checked every engine cycle and feed tick) halts dispatch immediately when present on disk.

## Phase 7: Incident Response Runbook
1. **Engage kill switch immediately**: create the configured `KILL_SWITCH_FILE` marker or run `bot --kill-switch-engage --reason "<incident>"`.
2. **Preserve evidence**: snapshot `HFT_SUBMISSION_JOURNAL`, `HFT_REALIZED_PNL_LEDGER`, and `journalctl` / process logs.
3. **Rotate credentials**: revoke RPC API keys, Jito DBI UUID, and signing keys; transfer remaining funds to a cold reserve wallet.
4. **Post-mortem & reconciliation**: replay finalized transactions against the double-entry ledger until `residual == 0` before any restart.
