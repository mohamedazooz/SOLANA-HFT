# Risk and Rejection Policy

Reject if any of the following holds:
- account owner, discriminator, layout or version is unexpected
- pool inactive, paused or incompatible
- required bin arrays/bitmap/mint/fee state is missing
- state is stale, incoherent or fork-invalidated
- unsupported Token-2022 extension or missing hook accounts
- quote parity has not been proven for the pinned program version
- any fee input is unknown or counted ambiguously
- conservative net profit is below threshold
- daily realized loss reaches `risk.max_daily_loss_lamports`
- the rolling 60-second submission count reaches `risk.max_trades_per_minute`
- finalized-RPC reconciliation reports a byte mismatch, a slot lag beyond the
  configured bound, or a missing tracked account
- the priority-fee source is unavailable or returns an invalid estimate
- transaction v1 size (4,096 bytes), 64 inline-address, compute-unit,
  loaded-account-data or heap constraints fail; v1 has no Address Lookup Tables
- final-message simulation fails or has unexpected logs
- blockhash/landing window is unsafe
- signer/provider integrity is uncertain.

The kill switch is independent of route strategy and blocks new submissions immediately.

The mutable limits live in `arb_strategy::risk::RiskLedger` and are composed
with the stateless gate by `RiskGate::admit_with_ledger`. A zero limit
disables that check; live mainnet-beta configuration requires both limits to
be positive (`Config::validate`).
