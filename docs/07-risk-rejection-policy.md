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
- transaction v1 size (4,096 bytes), 64 inline-address, compute-unit,
  loaded-account-data or heap constraints fail; v1 has no Address Lookup Tables
- final-message simulation fails or has unexpected logs
- blockhash/landing window is unsafe
- signer/provider integrity is uncertain.

The kill switch is independent of route strategy and blocks new submissions immediately.
