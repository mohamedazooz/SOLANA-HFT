# Production Gates

No mainnet live submission until:
1. Program IDs, SDK/IDL revisions and source commits are pinned.
2. Meteora quote parity passes for every supported pool/mint mode.
3. Kamino borrow/repay and fee rules are source-verified.
4. Two-pool transaction simulation and rollback tests pass.
5. Token-2022 support/rejection matrix is explicit.
6. Feed reconnect, freshness and fork behavior are tested.
7. Final Transaction v1 envelope size (4,096 bytes), inline addresses (64),
   compute units, loaded-account data and heap limits are checked.
8. Signer is isolated and secrets are managed safely.
9. Kill switch, notional/loss caps and operator controls are tested.
10. Shadow soak validates predicted-vs-realized accounting.
11. Independent security review has no unresolved critical/high issues.
12. Human owner approves capped canary and production mode.
13. Jito routing is version-aware: small bundles retain Block Engine; v1
    transactions above 1,232 bytes use allowlisted BAM DBI. Obtain DBI access,
    validate the deployed region/leader route and verify landing by signature.

## Gate status assessment (engineering close-out)

Honest status per gate at the completion of the library + bot implementation.
"Pass" means tested evidence exists in-tree; anything else is explicitly open.

| # | Gate | Status | Evidence / gap |
|---|---|---|---|
| 1 | Pins (program IDs, SDK/IDL commits) | Pass | `arb-config::pins` constants verified against official sources; `Cargo.toml` pins workspace versions. IDL hashes are not yet recorded on disk. |
| 2 | Meteora quote parity | Pass (fixture-level) | DLMM quote engine tested against bin-traversal reference math and TS-style references in fixtures. Not exhaustively verified across all supported pool/mint mode combinations on live data. |
| 3 | Kamino borrow/repay fee rules | Pass | kLend adapter reproduces the on-chain flash-loan fee math (`flash_loan_fee_sf`, minimum origination fee) with source-derived constants. |
| 4 | Two-pool simulation + rollback | Pass | Engine cycle tests cover simulate-only vs submit, rollback semantics via flash-loan failure, and kill-switch pre-emption. |
| 5 | Token-2022 matrix | Partial | Token-2022 detection, extension parsing, and transfer-fee handling are implemented and tested; the full rejection matrix against real Token-2022 pools is not exhausted. |
| 6 | WebSocket reconnect/freshness/fork | Partial | Fork regression detection, staleness/coherence rejection and replay tests pass. The bot binary uses one Solana PubSub WebSocket connection with ordered endpoint failover. Disconnects stop quoting until a complete HTTP snapshot rebuild succeeds. A finalized-RPC reconciliation loop now invalidates/rebuilds on divergence. Provider fault-injection and end-to-end reconnect/rebuild evidence are still required. |
| 7 | Transaction v1 size/resources | Partial | Code enforces the 4,096-byte v1 envelope, 64 inline addresses, explicit transaction-config CU/data limits, and bin-array bounds. Linux workspace compilation and focused tests have passed; full CI, a real 4,096-byte v1 RPC round trip and deployed-path resource evidence are still required before this gate is marked Pass. |
| 8 | Signer isolation | Pass | Signing material is loaded only when the landing policy is `LiveSubmit`; read-only/shadow provably hold no keys. URL secrets are redacted in logs. |
| 9 | Kill switch + caps + operator controls | Pass | Kill switch engages on fatal state errors and on a configurable consecutive-failure threshold; notional/CU/tip/slippage caps are config-enforced with mainnet safety validation. Daily realized-loss and rolling trade-rate limits are enforced by `RiskLedger`; live mainnet-beta requires both to be positive. A manual kill-switch stop (the marker file) now LATCHES: it survives `KILL_SWITCH_AUTO_RESET_AFTER_SECS` and process restarts while the marker file exists and is cleared only by an explicit operator action (`crates/arb-strategy/src/risk.rs::KillSwitch::engage_manual`). Canary exposure ceilings (`CANARY_MAX_*`) follow `APP_MODE` at every config path and conflicting `CONFIG_PROFILE`/`APP_MODE` combinations are rejected. |
| 10 | Shadow soak (predicted vs realized) | Open | Tooling exists (shadow mode reports net profit and CU per cycle; measured landing EWMA, daily-loss ledger, reconciliation and Prometheus metrics are wired) but a soak campaign against live mainnet data has not been run. |
| 11 | Independent security review | Open | Not performed. The workspace is fuzz/property-tested but no external review exists. |
| 12 | Human approval for canary/production | Pass (code gate) / Open (sign-off) | The config validator now enforces the human opt-in mechanically: live submission requires `APP_MODE=production` (or canary) + `ENABLE_LIVE_SUBMIT=true` + an enabled signer + `I_UNDERSTAND_LIVE_TRADING=1`, and defaults are Shadow/live-off (`crates/arb-config/src/validate.rs::validate_live_execution_gate`). A recorded operator sign-off for a specific deployment still does not exist. |
| 13 | Jito txv1 bundle ingest | Partial | Dispatcher preserves Block Engine for <=1,232 bytes and routes 1,233..4,096-byte v1 envelopes to authenticated BAM DBI; all non-V1 envelopes and >4,096-byte transactions are rejected. Official BAM docs and reference client confirm DBI v1 limits. DBI allowlisting, region selection, live landing and status reconciliation are not yet proven with this bot's credentials. |

### Bottom line

The protocol libraries and existing engine tests remain the baseline; the new
WebSocket worker and reconnect orchestration still require a clean build, test
run, provider fault-injection and shadow soak. The system is NOT
production-approved: gates 6, 7 (partial), 10, 11, 12 and 13 (partial) remain incomplete
until their evidence exists. Submission must remain disabled by configuration until then.

### Ops layer (2026-12-01)

Dynamic priority fee, measured landing EWMA, daily-loss/trade-rate ledger,
finalized reconciliation and Prometheus metrics are implemented (see
docs/adr/0001-production-ops-layer.md). These close the "tooling exists" gap
for gates 6/9/10 but are not gate evidence: no provider fault-injection,
no shadow soak, no independent review and no human approval. Live submission
remains disabled by default.

## HTTP provider and provenance gate (2026-11-30)

- [x] Wire the existing health-aware `ProviderRegistry` into bootstrap,
  recovery and newly discovered account reads.
- [x] Keep HTTP account reads out of the WebSocket notification hot path.
- [x] Keep each `getMultipleAccounts` response bound to one provider and
  reject malformed response cardinality before key mapping.
- [x] Redact endpoint query credentials from provider IDs/logs.
- [ ] Validate primary/backup RPC and WebSocket endpoints with the operator's
  current `.env` on the deployment host and record date/latency.
- [x] Unit-test primary provider account failure and verify the registry
  retries the complete Clock + account bundle on one backup provider.
- [ ] Fault-inject a real HTTP endpoint failure on the deployment host and
  verify backup recovery/latency with the actual provider credentials.
- [ ] Run a WebSocket disconnect/reconnect soak; verify all tracked accounts
  are resnapshotted before quote evaluation resumes.
- [ ] Obtain actual Geyser write-version provenance if required. Standard
  JSON-RPC PubSub exposes context slot but not Geyser `write_version`; the
  local monotonic sequence remains an arrival-order tie-breaker only.
