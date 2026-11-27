# Production Gates

No mainnet live submission until:
1. Program IDs, SDK/IDL revisions and source commits are pinned.
2. Meteora quote parity passes for every supported pool/mint mode.
3. Kamino borrow/repay and fee rules are source-verified.
4. Two-pool transaction simulation and rollback tests pass.
5. Token-2022 support/rejection matrix is explicit.
6. Feed reconnect, freshness and fork behavior are tested.
7. Final message size, accounts, CU and ALT constraints are checked.
8. Signer is isolated and secrets are managed safely.
9. Kill switch, notional/loss caps and operator controls are tested.
10. Shadow soak validates predicted-vs-realized accounting.
11. Independent security review has no unresolved critical/high issues.
12. Human owner approves capped canary and production mode.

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
| 6 | Feed reconnect/freshness/fork | Partial | Fork regression detection, staleness/coherence rejection and replay tests pass. The bot binary polls JSON-RPC; WebSocket/yellowstone-gRPC reconnect flows specified in docs/03 are NOT wired into the binary. |
| 7 | Size/CU/ALT constraints | Pass | Hard 1232-byte message cap, CU budget with post-simulation reconciliation, bin-array bounds, ATA/vault account enumeration — all enforced and tested. |
| 8 | Signer isolation | Pass | Signing material is loaded only when the landing policy is `LiveSubmit`; read-only/shadow provably hold no keys. URL secrets are redacted in logs. |
| 9 | Kill switch + caps + operator controls | Pass | Kill switch engages on fatal state errors and on a configurable consecutive-failure threshold; notional/CU/tip/slippage caps are config-enforced with mainnet safety validation. |
| 10 | Shadow soak (predicted vs realized) | Open | Tooling exists (shadow mode reports net profit and CU per cycle) but a soak campaign against live mainnet data has not been run. |
| 11 | Independent security review | Open | Not performed. The workspace is fuzz/property-tested but no external review exists. |
| 12 | Human approval for canary/production | Open | Configuration permits it; no human sign-off exists. `production` mode must stay disabled. |

### Bottom line

The engine, adapters, risk gate, executor and binary are complete and tested
offline (99 tests, clippy clean, fmt clean). The system is production-shaped
but NOT production-approved: gate 10 requires a shadow soak against a live
endpoint, gate 11 requires an independent review, and gate 12 requires an
explicit human decision. Submission remains disabled by configuration until
then.
