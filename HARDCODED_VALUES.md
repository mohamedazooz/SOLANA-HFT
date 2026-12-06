# HARDCODED_VALUES

The project already migrated operational parameters to centralized ENV config
(`crates/arb-config/src/{env,validate}.rs`, `.env.example`). Classification of
what remains:

## A. Protocol constants (correctly hardcoded, verified)
| Value | Location | Justification |
|-------|----------|---------------|
| `TX_V1_MAX_SIZE = 4096` | `arb-tx/src/lib.rs:58` | SIMD-0296 envelope limit |
| `TX_V1_MAX_ADDRESSES = 64` | `arb-tx/src/lib.rs:63` | SIMD-0385 runtime limit |
| `TX_V1_VERSION_BYTE = 0x81` | `arb-tx/src/lib.rs:55` | v1 prefix |
| `MAX_COMPUTE_UNIT_LIMIT = 1_400_000` | `arb-tx/src/lib.rs:70` | runtime per-tx CU cap |
| `MIN_BUNDLE_TIP_LAMPORTS = 1000` | `arb-tx/src/lib.rs:67` | Jito auction floor (also `MIN_BUNDLE_TIP_LAMPORTS` env) |
| `BASE_FEE_LAMPORTS_PER_SIGNATURE = 5000` | `arb-tx/src/lib.rs:951` | mainnet base fee (override `LAMPORTS_PER_SIGNATURE`) |
| `SF60_ONE = 2^60` | `arb-math/src/lib.rs:13` | Kamino U68F60 scale |
| `WSOL_MINT` | `arb-strategy/src/costs.rs:11` | wrapped SOL identity |
| Raydium/DAMM/DLMM fee `1e6`/`1e9`/`1e4` scales | respective crates | protocol fee denominators |

## B. Mathematical constants (centralized)
`STEP_BPS_SCALE=10_000`, `Q64_ONE=2^64` (`optimizer.rs`), SF60 rounding — all in
`arb-math`/`arb-strategy`, documented.

## C. Runtime configuration (ENV-owned) — full list in `.env.example`
Cluster/RPC/WS, signer backend, discovery mode, risk limits (`MAX_NOTIONAL_RAW`,
`MAX_SLIPPAGE_BPS`, `MAX_PRIORITY_FEE_LAMPORTS`, `MAX_TIP_LAMPORTS`,
`MAX_DAILY_LOSS_LAMPORTS`, `MAX_TRADES_PER_MINUTE`), CU budget
(`COMPUTE_UNIT_LIMIT`, `COMPUTE_UNIT_LIMIT_MODE`, `CU_SAFETY_MARGIN_BPS`),
sizing (`BORROW_*`, `OPTIMIZER_CANDIDATES`, `MIN_LOAN_AMOUNT`,
`MAX_DISCOVERY_ROUNDS`, `EVAL_PARALLELISM`), protocol bounds
(`MAX_BIN_ARRAYS_PER_SWAP`, `METEORA_QUOTE_BIN_ARRAYS_TAKE`,
`RAYDIUM_CLMM_*`, `DAMM_DEPTH_STEP_BPS`), Jito, runtime/continuity, observability.

## D. Secrets
Never in source. `SIGNER_BACKEND=env` only for mainnet production
(`validate.rs:63-71` rejects file keypairs). `.env.example` contains no secrets;
`.gitleaks.toml` + CI secret guard enforce this.

## E. Safety invariants (cannot be bypassed by config)
Repayment coverage (`arb-tx`), owner/discriminator/layout checks (adapters),
slot-skew coherence (`arb-state`), risk gate, double-entry zero-sum
(`costs.rs`), live-mode bound enforcement (`validate.rs:59-92`).

## F. Test fixtures
Isolated under `#[cfg(test)]` / `tests/` (e.g. `landing.rs` test constants,
`clmm.rs:1299` fixture panic). Not reachable from production config.

## Residual (documented, not yet ENV)
- `MAX_DISCOVERY_ROUNDS=8` and `MAX_LIVE_ROUTE_HOPS=3` are `const` in
  `arb-executor/src/engine.rs:43,108` (capped for V1 64-address/size safety).
- `MAX_MULTI_HOP_ROUTES_PER_LOOP=8` (`cycle.rs:18`).
These are conservative safety caps; promoting them to ENV is a low-risk change
but was left to avoid altering execution bounds without Devnet evidence.