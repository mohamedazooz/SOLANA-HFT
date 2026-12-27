# arb-pool-filter

Two-stage pool/route filter for atomic **Kamino flash-loan** arbitrage on
Solana, packed into **Transaction v1** (SIMD-0385, no ALTs), fed by
WebSocket `accountSubscribe` + `slotSubscribe`. It eliminates dead, unsafe,
illiquid, stale, or unprofitable routes *before* optimal loan sizing
(`quote_fn` is injected by the caller), with **zero heap allocations on the
hot path**.

Supported curves: Raydium CPMM / PumpSwap (`ConstantProduct`), Orca /
Raydium CLMM (`Clmm`), classic Meteora DLMM `lb_clmm` (`Dlmm`),
StableSwap incl. tight `USDT/USDC` (`StableSwap`), Raydium AMM v4
(`AmmV4`), Meteora DAMM v1/v2 (`DammV1`/`DammV2`), and Meteora DLMM Pro
(`DlmmPro`, tick-based — not `lb_clmm` bins).

## Major pairs & venues (`majors.rs`)

`MAJOR_MINTS` (26 mints: SOL, USDC, USDT, PYUSD, FDUSD, WETH, cbBTC,
WBTC, JitoSOL/mSOL/bSOL/stSOL/INF, JUP, RAY, ORCA, PYTH, JTO, DRIFT,
MNDE, TNSR, BONK, WIF, POPCAT, FARTCOIN, PENGU) and `MAJOR_PAIRS`
(38 pairs: stable↔stable, SOL↔stable, SOL↔LST, wrapped↔USDC,
SOL↔bluechip, SOL↔meme, …) are the discovery catalog. `FilterConfig::default`
allowlist = all major mints. Every pair is searched on all 10 venues
(`Venue::ALL`); pool addresses are discovered dynamically at runtime.

`SEED_POOLS` is a verified snapshot (2026-12-27) of famous deep pools
(Raydium CLMM + Orca SOL/USDC, Orca cbBTC/USDC, Raydium SOL/USDT,
USDC/USDT, SOL/JitoSOL, SOL/RAY, RAY/USDC, AMMv4 RAY/SOL) used as
bootstrap hints — the static gate always re-validates the live account.

| Venue | Program ID | Curve |
|---|---|---|
| `RaydiumCpmm` | `CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C` | ConstantProduct |
| `RaydiumClmm` | `CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK` | Clmm |
| `RaydiumStable` | `5quBtoiQqxF9Jv6KYKctB59NT3gtJD2Y65kdnB1Uev3h` | StableSwap |
| `RaydiumAmmV4` | `675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8` | AmmV4 |
| `OrcaWhirlpool` | `whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc` | Clmm |
| `MeteoraDlmm` | `LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo` | Dlmm |
| `MeteoraDammV1` | `Eo7WjKq67rjJQSZxS6z3YkapzY3eMj6Xy8X5EQVn5UaB` | DammV1 |
| `MeteoraDammV2` | `cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG` | DammV2 |
| `MeteoraDlmmPro` | `dPro1D5wiqnGMH8vMDG23jh35btTHoWdyqXjqkqxe8n` | DlmmPro |
| `PumpSwap` | `pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA` | ConstantProduct |

> ⚠️ **PYUSD**: catalogued, but its mint has an active
> `PermanentDelegate` (+ transfer hook, confidential extensions) on-chain,
> so the static gate rejects PYUSD pools fail-closed (`MintUnsafe`).
> That is intentional — revisit only with an explicit allowlist decision.
> ⚠️ PumpSwap's program is `pAMMBay6oceH9f…` (official pump.fun docs);
> `6EF8rrecth…` is the bonding-curve program, a different program.

## Pipeline

```mermaid
flowchart LR
    subgraph WS["WebSocket ingestion (ws_adapter.rs)"]
        A[accountSubscribe processed] --> S[MarketSnapshot<br/>fixed slots, atomic]
        T[slotSubscribe] --> S
        D[disconnect / gap] -->|mark ALL dirty| S
    end
    subgraph BG["Background (cold)"]
        P[PoolMeta + MintMeta<br/>parse_mint_meta TLV] --> G1[static_gate::evaluate_static]
        K[KaminoReserveMeta<br/>live fee_sf -> ppm] --> G1
        G1 -->|StaticPoolProfile| F[(profile cache)]
    end
    subgraph HOT["Hot gate (zero-alloc)"]
        S --> G2[hot_gate::evaluate_hot_route]
        F --> G2
        C[FilterConfig] --> G2
        G2 -->|WsStale / Skew / Dirty| R1[reject + metric]
        G2 -->|spot <= fees| R2[reject + metric]
        G2 -->|depth / imbalance / cap| R3[reject + metric]
        G2 -->|v1 bytes > 4096 or CU| R4[reject + metric]
        G2 --> Q[quote_fn amount_in]
        Q -->|net > buffer| OK[CandidateRoute]
        Q -->|otherwise| R5[reject + metric]
    end
    OK --> SZ[optimal sizing / arb-tx seal]
```

## Files

| File | Role |
|---|---|
| `config.rs` | `FilterConfig`, defaults + fail-closed `validate()` |
| `majors.rs` | Major mint/pair catalog, 10-venue registry, verified seed pools |
| `bridge.rs` | `LiveBridge`: WS updates → snapshot → metered hot gate (P0 wiring) |
| `cache.rs` | P1 fetch discipline: slot cache, ≤100-key batch planner, 80% token bucket, jittered capped backoff |
| `types.rs` | `RejectReason`, pool/mint/reserve meta, `LegView`/`RouteView`, fee helpers |
| `ws_adapter.rs` | `MarketSnapshot`: pre-allocated fixed slots, heartbeat, Dirty-on-gap |
| `static_gate.rs` | Stage 1: lifecycle, Token-2022 safety, Kamino allowlist, curve class |
| `hot_gate.rs` | Stage 2: freshness/skew, spot, depth, v1 bytes/CU, profit buffer |
| `metrics.rs` | Lock-free `AtomicU64` counters per `RejectReason` (+ sampled logs) |

## Hot-gate check order (fail-fast)

1. Route is a cycle in the borrow mint, chained, ≤ `max_hops`, no pool repeated.
2. WS heartbeat age ≤ `max_ws_silence_ms`; no leg Dirty; every leg within
   `max_slot_lag` of head; cross-leg spread ≤ `max_leg_slot_skew`.
3. Kamino reserve active/flash-enabled/allowlisted; candidate amount capped
   by `available_amount` minus utilization buffer.
4. Spot: fee-exclusive marginal product (Q64) must strictly exceed Kamino
   fee + venue fees + Token-2022 transfer fees (borrow mint charged twice:
   borrow + repay).
5. Depth: CP/Stable input vault or CLMM/DLMM active tick/bin ±N liquidity
   ≥ quoted amount × `min_depth_multiplier` (never TVL/volume); StableSwap
   imbalance ≤ `max_imbalance_bps`.
6. Transaction v1 (no ALTs): deduplicated static keys (≤64), serialized
   estimate ≤ `max_tx_bytes` (4096), CU ≤ `max_cu`.
7. `quote_fn` output must strictly exceed amount + Kamino fee + converted
   lamport costs + max(raw buffer, bps buffer).

## Tuning notes

| Knob | Default | Guidance |
|---|---|---|
| `max_slot_lag` | 1 | WS jitter makes 1 the floor; 0 rejects almost everything under burst. |
| `max_leg_slot_skew` | 1 | The depeg killer: Pool A at S, Pool B at S−2 is a stale-arbitrage mirage. |
| `max_ws_silence_ms` | 1000 | Circuit breaker; raise only if the provider heartbeat is slower than 1s. |
| `min_depth_multiplier` | 15× | Depth vs. `candidate_loan_amount` actually quoted, not `min_trade_size` alone. |
| `adjacent_depth_n` | 2 | Caller-side: how many neighbouring ticks/bins are summed into `effective_depth_in`. |
| `max_imbalance_bps` | 500 (5%) | Tight stable pairs: lower (100–200) if depeg risk dominates. |
| `min_profit_buffer_{raw,bps}` | 0 / 0 | Both must be met; bps buffer scales with loan size. |
| `reserve_utilization_buffer_bps` | 0 | Leave headroom vs. `available_amount` races (other borrowers). |
| `v1_config_allowance_bytes` | 64 | Covers v1 header/`TransactionConfig`; exact size is arb-tx's at seal time. |
| `kamino_cu_overhead` | 60_000 | Borrow+repay+`Instructions` sysvar introspection; measure from sims. |
| `network/priority/jito lamports` + `raw_per_lamport` | — | Lamport costs are converted (ceil) to borrow-mint raw units; no rate ⇒ reject. |

## Invariants / boundaries

- Integer math only: checked ops + `arb-math` 256-bit intermediates; no
  `f32`/`f64` in decisions; no `.unwrap()`/`.expect()` in production paths.
- Kamino fee ppm is derived from the live reserve SF60 fee
  (`kamino_flash_fee_ppm_from_sf60`, ceil) — never hardcoded. The
  `u64::MAX` sentinel means flash loans disabled.
- Token-2022: unknown TLV extensions reject by default; `TransferHook`
  (unless allowlisted), active `PermanentDelegate`, `NonTransferable`,
  frozen default account state, and paused mints reject; active freeze
  authority rejects per `reject_freeze_authority`.
- This crate does no I/O, builds no instructions, signs nothing. Exact
  v1 sizing/sealing remains `arb-tx`; DEX quotes remain the adapters.

## Verify

```bash
cargo test -p arb-pool-filter
cargo clippy -p arb-pool-filter --all-targets -- -D warnings
```
