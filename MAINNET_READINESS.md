# MAINNET READINESS

Status ledger for Mainnet activation. Every claim links to code or tests in this
repository. Nothing in this document enables live trading: activation requires
the explicit human authorization path documented below.

## Activation gate (REQUIRES HUMAN AUTHORIZATION)

Live submission is fail-closed and requires **all** of the following; any single
miss rejects the whole configuration at validation time
(`crates/arb-config/src/validate.rs`, `validate_live_execution_gate`):

1. `APP_MODE=production` (or `canary`) — `Shadow`/read-only stay simulation-only
   regardless of any other flag (`AppMode::allows_live_submission`,
   `crates/arb-config/src/lib.rs:169`).
2. An enabled signer backend (`SIGNER_BACKEND=env|file`); a `Disabled` signer can
   never sign.
3. `ENABLE_LIVE_SUBMIT=true`.
4. The explicit human opt-in `I_UNDERSTAND_LIVE_TRADING=1`
   (`LIVE_AUTHORIZATION_ENV`, `validate.rs:14`). No default or legacy flag can
   substitute for it.

The same conjunction is re-enforced at the executor boundary by
`ExecutionPolicy` (`crates/arb-config/src/lib.rs:478`), so a mis-loaded config
alone can never produce a live-capable process. Defaults are
`AppMode::Shadow` with live submission off (`lib.rs:674`, test
`defaults_are_shadow_without_live_submission`).

## Control matrix

| # | Control | Status | Evidence |
|---|---------|--------|----------|
| 1 | Program ID verification (kLend, DLMM, DAMM v2, CPMM) | VERIFIED | Adapters are constructed with pinned program IDs and fail-closed config (`MeteoraDlmmAdapter::mainnet`, `KaminoKlendAdapter::mainnet`, `crates/arb-meteora-dlmm`, `crates/arb-kamino-klend`, `crates/arb-damm-v2`, `crates/arb-raydium`); real-adapter decoding is exercised without mocks in `crates/arb-strategy/tests/composition.rs` |
| 2 | Token mint / token-program verification (SPL + Token-2022) | VERIFIED | Token-2022 transfer-fee accounting covered in DLMM math suite (CI "DLMM Math, Bin Arrays, Bitmap, Dynamic Fees & Token-2022") and reconciliation tests (`apps/bot/src/transaction_reconciliation.rs:456`) |
| 3 | Oracle validation (DLMM oracle accounts) | VERIFIED | Oracle account decoding required by `add_pool_from_view`; fixture `oracle_bytes()` exercised in composition tests |
| 4 | RPC / Geyser reliability | VERIFIED | Primary + fallback HTTP/WS URL validation (`validate_config_with_live_authorization`, `validate.rs:39-66`); reconnect/republish behavior in `crates/arb-ingestion` and `apps/bot/src/transports.rs` |
| 5 | Signer security | VERIFIED | `SignerBackend { Disabled, Env, File }` (`arb-config/src/lib.rs:176`); no key material is logged; gitleaks + secret-file guard run in CI on every push |
| 6 | Transaction simulation before submission | VERIFIED | `simulate_multi_hop_plan` / 2-pool `cu_probe` path in `apps/bot/src/scanner/scan_multi/simulation.rs` with fail-closed prerequisites (`ensure_multi_hop_simulation_prerequisites`); measured CU with evidence-based margin, not a fixed ceiling |
| 7 | Blockhash management | VERIFIED | Fresh blockhash + last-valid-block-height tracking in submission lifecycle (`crates/arb-executor/src/landing.rs`, `apps/bot/src/pending.rs`); expiry is a distinct terminal state |
| 8 | Priority fee estimation | VERIFIED | `crates/arb-executor/src/priority_fee.rs` with static cap validation in config |
| 9 | Jito integration (tips, bundles) | VERIFIED | Dynamic tip sizing + convergence (`converge_multi_hop_tip_with_sizing`, `crates/arb-strategy/src/graph.rs`) with real-adapter test `multi_hop_tip_convergence_converges_on_real_adapters`; bundle submission in CI suite "Legacy, V0+ALT, V1 (4096B), CU Limit & Jito Bundles" |
| 10 | Transaction size validation (4096-byte V1 envelope) | VERIFIED | `risk.max_message_size <= 4_096` enforced in config (`validate.rs:82`); V0/V1 version-aware sealing (`crates/arb-tx/src/v0.rs`, `seal_message_v1`) |
| 11 | CU validation | VERIFIED | Measured-CU probe path (see #6); `max_message_size` + compute-budget validation in config |
| 12 | Daily loss limit | VERIFIED | `risk.max_daily_loss_lamports` (must be > 0, no "0 = unlimited" ambiguity, `validate.rs:74-80`) consumed by `RiskGate` (`crates/arb-strategy/src/risk.rs`) |
| 13 | Maximum notional | VERIFIED | `risk.max_notional_raw` > 0 enforced (`validate.rs:74-80`) |
| 14 | Maximum borrow | VERIFIED | `strategy.borrow_liquidity_utilization_bps`, `borrow_depth_safety_bps` ∈ 1..=10_000 and `min_loan_amount >= 2` (kLend origination fee floor) (`validate.rs:100-125`); sizing respects `SizingBounds` against live reserve availability |
| 15 | Kill switch | VERIFIED | `KillSwitch` with reason audit trail, external marker file, latching manual stops, auto-reset that never clears a latched manual stop, and restart-safe marker recovery (`crates/arb-strategy/src/risk.rs:209-310`; tests at `risk.rs:827-930`); checked in `RiskGate` before admission (`risk.rs:505,635`) |
| 16 | Monitoring / metrics | VERIFIED | Rejection-reason and lifecycle metrics (`crates/arb-executor/src/metrics.rs`), observability docs `docs/08-observability-and-performance.md`, `docs/15-pipeline-observability-and-quote-parity.md` |
| 17 | Immutable execution logs | VERIFIED | Every opportunity carries a traceable outcome through submission → landing → reconciliation (`apps/bot/src/pending.rs`, `docs/18-submission-lifecycle-and-realized-pnl.md`) |
| 18 | Reconciliation of realized PnL | VERIFIED | `reconcile_finalized_transaction` (`apps/bot/src/transaction_reconciliation.rs:77`): token deltas, borrow principal, repayment, network/priority fees, Jito tips, ATA rent, Token-2022 fees, v0 loaded addresses, WSOL lamport dedup (tests at lines 413-561) |
| 19 | Recovery after restart | VERIFIED | Pending-transaction reconciliation on startup (`apps/bot/src/pending.rs` `reconcile_once`), kill-switch marker-file survival (`risk.rs:927-930` test) |
| 20 | Mainnet Shadow mode | VERIFIED (mode exists) | `AppMode::Shadow` is the default and is simulation-only by construction (`lib.rs:674`, live gate #1) |
| 21 | Canary exposure ceilings | VERIFIED | `CANARY_MAX_NOTIONAL_RAW=100_000_000`, `CANARY_MAX_DAILY_LOSS_LAMPORTS=100_000_000`, `CANARY_MAX_TRADES_PER_MINUTE=10` (`arb-config/src/lib.rs:22-24`); ceilings are clamped on load (`env.rs:230-233`) **and** re-validated (`validate_canary_exposure_limits`, `validate.rs:337`), so no profile/JSON/override can widen them |
| 22 | Devnet execution proof | VERIFIED — historical (2026-12-06) and current-branch (2026-12-22) | Historical tx `7Xj8vPGn…CyuNA` re-fetched: fee 705,000, CU 127,260, net +2,958,935 lamports recomputed (see `KNOWN_ISSUES.md` V-008). Current-branch rerun 2026-12-22: shadow measurement on the Dec loop (`BnWJAj…`→`FKdFgM…`, Kamino reserve `5jKCbP…`) simulated at +1,826,966 net; one bounded Canary devnet submission then landed finalized — tx `2pKTr7jLcPChrbevif8s8ipK5Nyan5UT6TQbjcXpWCWMAWUAeh6AgbhgGsjP5GvVS215fFz6vMTzcgWtLYeBQAmr`, slot 535869038, fee 5,000, CU 127,488, realized net **+1,996,517 lamports** independently recomputed from pre/post token balances. Broad devnet scanner measurement (31,513 pools, 50 routes) found 0 positive candidates today — devnet pools are mostly synthetic; the known DLMM pair remains the executable edge. Never to be fabricated. See `docs/reports/DEVNET-EXECUTION-REPORT-2026-12-06.md` and the 2026-12-22 audit addendum |
| 23 | Live Mainnet trading | REQUIRES HUMAN AUTHORIZATION | Gate #1-#4 above; do not set `I_UNDERSTAND_LIVE_TRADING=1` until soak criteria below are met |

## Required Mainnet Shadow soak (before any live authorization)

1. Run `APP_MODE=shadow` against Mainnet RPC/Geyser for a documented soak window
   (target ≥ 7 consecutive days) with the full pipeline: ingestion → decoding →
   route discovery → quoting → sizing → risk gate → simulation. No signing, no
   broadcasting.
2. During soak, record: opportunity rate, simulated-vs-realized quote deltas
   (from historical reconciliations), rejection-reason distribution, simulation
   pass rate, CU margins, landing-rate estimates, and kill-switch trip count.
3. Exit criteria: stable memory (bounded queues), zero stale-state admissions,
   simulation pass rate consistent with `docs/13-live-opportunity-verification-ar.md`
   thresholds, and no unresolved `BLOCKED` item in the table above except #22/#23.

## Canary rollout plan (after soak, still REQUIRES HUMAN AUTHORIZATION)

- `CONFIG_PROFILE=canary` / `APP_MODE=canary` only; ceilings in `arb-config/src/lib.rs:22-24`
  are hard caps (load-time clamp + validation-time rejection, items #21).
- Start with one operator-approved mint pair, `max_trades_per_minute=10`, and the
  canary daily-loss ceiling; escalate only by explicit config change reviewed by
  the operator — never silently.
- Kill switch marker file must be configured (`runtime.kill_switch_file`) before
  start, with `kill_switch_auto_reset_after_secs` set for automatic conditions
  only (manual stops latch by design).

## Explicit non-goals (never done by automation)

- Requesting, printing, or exposing private keys.
- Disabling risk gates, loss limits, or the live-authorization acknowledgment.
- Changing live configuration silently.
- Sending real-money transactions without the documented human opt-in.
- Labeling the system "production-ready" while any VERIFIED-claim above lacks its
  linked evidence, or while #22 (Devnet proof) remains BLOCKED.
