# ADR 0002 — Landing-aware loan sizing and bounded WebSocket event batches

- **Status:** Accepted for implementation on `fix/comprehensive-hft-hardening-2026-12-02`
- **Date:** 2026-12-02
- **Scope:** `arb-strategy`, `arb-executor`, `arb-ingestion`, and the bot wiring.

## Context

The repository already contains a fee-bucketed EWMA `LandingTracker`, an exact integer `expected_value` helper, and a bounded WebSocket event channel. The production path records landing outcomes but does not consume the measured probability during candidate selection. The bot also performs an expensive full evaluation cycle for every individual account event, even when many account notifications are already queued.

## Decisions

1. Keep the risk gate and live-submit release block unchanged. Landing probability is a ranking objective only and can never bypass or replace risk admission.
2. Add an optimizer scoring hook while preserving the existing max-net-profit API for callers/tests. The bot's engine uses `(expected_value, net_profit)` as a deterministic lexicographic score.
3. For each sizing candidate, calculate the same candidate-specific dynamic tip and convert that tip to loan-mint raw units conservatively before calculating EV. Fee-bucket lookup uses priority fee + tip. When the EWMA is cold, use a configurable conservative prior; after enough observations, the fee bucket/global EWMA is used.
4. Add bounded feed event batching. Contiguous account notifications are grouped without dropping updates; slot heartbeats may be collapsed because they do not mutate account state. Connected/disconnected control events remain ordering barriers. The bot applies every account update and performs one expensive engine cycle for the batch.
5. Any unhealthy feed, queue overflow, slot regression, snapshot uncertainty or failed recovery continues to fail closed and prevents evaluation.
6. Wire the existing Meteora bin-array quote count setting to the adapter and validate it against the hard risk cap.
7. Correct signed EV floor rounding: for negative values, `floor(-x) = -ceil(x)`. Reject malformed probabilities outside `[0,1]`.

## Consequences

- Candidate selection accounts for actual measured landing behaviour and candidate-specific bundle bid, without changing the final min-profit or risk admission rules.
- Feed bursts require fewer full engine/simulation cycles while each update still passes slot/order validation.
- The optimizer and ingestion public surfaces receive additive APIs/variants. Tests must verify legacy API behaviour, control-event barriers, bounded batch size, slot regressions and deterministic scoring.
- A prior is an assumption, not measurement; it is configurable and replaced by measured EWMA only after the configured minimum observations.
