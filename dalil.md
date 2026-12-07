# SOLANA-HFT Technical Guide (Discovery, Hot Path, Profit)

Canonical Arabic narrative: [`docs/reports/dalil.md`](docs/reports/dalil.md).

## Architecture (2026-12-07 audit)

- **Three boundaries**: see [`ARCHITECTURE.md`](ARCHITECTURE.md) (on-chain programs vs off-chain ingestion vs hot-path evaluation).
- **Discovery funnel stages**: `Engine::evaluate_loop_opportunity` in `crates/arb-executor/src/loop_eval.rs` records stages through risk admission; execution (compose/simulate/submit) is separate in `run_once`.
- **Profit breakdown**: `arb_types::ProfitBreakdown` attached to each evaluation for logs and regression tests.

## Snapshot policy

- `SnapshotView::coherent(max_slot_skew)` rejects incoherent bundles.
- Defaults: `max_slot_skew = 2`, `max_staleness_slots = 4` (`RiskConfig`).
- After WS overflow/backpressure: `FeedState` → internal HTTP rebuild (`apps/bot/src/feed.rs`); store marked uncertain until rebuild succeeds.

## Profit engine

`evaluate_loop` computes:

```text
gross = leg_b.amount_out - flash_total_repayment
net   = gross - convert_costs_conservative(lamport_costs)
```

DEX fees appear in `FeeLedger` for diagnostics only (not subtracted twice). Runtime rejection `net profit X below threshold Y` is **`RiskRejection::NetProfitBelowThreshold`** when risk gate runs on execution; discovery path records the same as `ProfitCalculated` with explicit reason.

## Configuration for discovery

- Manual loops: `LOOPS_FILE` / `LOOPS_JSON` / `config.strategy.loops`
- Auto: `DISCOVERY_MODE=auto` + `DISCOVERY_INVENTORY_FILE` (`apps/bot/src/bootstrap.rs`, `universe.rs`)

## Further reading

- [`DISCOVERY_AUDIT.md`](DISCOVERY_AUDIT.md)
- [`HOT_PATH_AUDIT.md`](HOT_PATH_AUDIT.md)
- [`KNOWN_LIMITATIONS.md`](KNOWN_LIMITATIONS.md)
- [`TEST_REPORT.md`](TEST_REPORT.md)