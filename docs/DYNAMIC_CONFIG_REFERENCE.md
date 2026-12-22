# Dynamic Configuration Reference

## Principle

Operational parameters are environment-tunable within validated bounds.
Safety invariants (kill switch, coherence, staleness, checked arithmetic,
nonnegative-gross and minimum-net validation, fee accounting, message
integrity, signer policy) are **not** configurable and cannot be disabled by
any environment value. `0` on a cap is a literal zero cap, never "unlimited";
use the explicit `UNLIMITED` token where the cap parser allows it. Shadow mode
may use unlimited notional/exposure/loss caps for controlled observation;
Mainnet live submission still rejects an unlimited normalized notional cap.

## Authoritative sources

| Layer | Source of truth |
|---|---|
| Typed risk/execution config | `arb_config::RiskConfig` (compute_unit_limit, compute_unit_limit_mode Fixed/Measured, cu_safety_margin_bps, min_net_profit_raw, max_priority_fee_lamports, max_tip_lamports, max_staleness_slots, max_slot_skew, max_notional_raw, allowlists) |
| Typed tx limits | `arb_strategy::tx_limits::TxExecutionLimits::from(&RiskConfig)` — overrides propagate (test `risk_config_overrides_propagate_into_limits`) |
| Scanner runtime knobs | `SCAN_*` env vars, parsed once at startup (apps/bot/src/scanner/scan_multi/run.rs), never inside the evaluation loop |
| Provider quotas | `documented_quota()` + `PROVIDER_WEIGHT_OVERRIDES` (apps/bot/src/scanner/scan_multi/providers.rs); verified table in `docs/PROVIDER_RATE_LIMITS.md` |

## Scanner environment variables (.env.example)

| Variable | Default | Meaning |
|---|---|---|
| `SCAN_MAX_REEVALS_PER_TICK` | `32` | Max dirty routes re-evaluated per tick; overflow stays dirty for the next tick (bounded CPU, no lost updates). |
| `SCAN_TOKEN_ACCOUNT_PREFILTER_MAX_KEYS` | `1000` | Max unique vault accounts read during optional discovery prefilter; larger sets are deferred to route-scoped Exact Quote validation to avoid unbounded startup RPC work. |
| `SCAN_TOKEN_ACCOUNT_BATCH_SIZE` | `100` | Unique SPL/Token-2022 vault accounts requested per discovery batch, bounded to 100. |
| `WEIGHTED_WS_SHARDING` | `1` (on) | Weight each provider's primary WS connection by its documented request-rate quota; `0` = uniform. |
| `PROVIDER_WEIGHT_OVERRIDES` | empty | Per-host weight overrides, format `host=weight,host=weight`. |
| `SCAN_WS_SHARD_SIZE` | `100` | Accounts per WS subscription shard. |
| `SCAN_MAX_POOLS_PER_DEX` | `500` | Discovery breadth cap. |
| `SCAN_MIN_NET_PROFIT_RAW` | `0` | Scanner-side reporting threshold (the executable gate remains `RiskConfig::min_net_profit_raw`). |
| `SCAN_PRIORITY_FEE_LAMPORTS` / `SCAN_JITO_TIP_LAMPORTS` | `0` | Scanner cost-model defaults; the executor reprices dynamically per cycle. |

## Dynamic (not env-configured) pricing

Priority fee and Jito tip are **dynamic per cycle**, not static env values:
`resolve_priority_fee_lamports` and `dynamic_tip_lamports`
(crates/arb-executor/src/engine.rs / crates/arb-strategy/src/evaluation.rs)
price from current state, are floored at `MIN_BUNDLE_TIP_LAMPORTS`, capped by
`RiskConfig::max_priority_fee_lamports` / `max_tip_lamports`, and are
re-evaluated through the gate **before** composition. The CU limit follows
`compute_unit_limit_mode` (Measured adds `cu_safety_margin_bps` +
`cu_fixed_overhead` on simulation-measured units; Fixed uses the configured
value), and measured CU exceeding the limit is a fail-closed rejection.

## Validation behavior

- Malformed env integers fail startup (typed parse, no silent fallback).
- The validated config snapshot is immutable for the process lifetime; there
  is no mid-run reload path, so the hot path never parses environment input.
