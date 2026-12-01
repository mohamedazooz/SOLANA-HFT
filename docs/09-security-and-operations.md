# Security and Operations

Pin Rust toolchain, Solana/Agave SDK family, Anchor version, Meteora SDK commit, Kamino source commit, program IDs and IDL hashes. Avoid incompatible duplicate Solana SDK versions.

Modes: offline fixtures → read-only live feeds → shadow quote/simulate → capped canary after human approval → production after independent review.

No production keys in source, CI, fixtures or logs. Isolate signer from parser/feed process where practical. Run dependency audit and SBOM. On ambiguous transaction status, query signature and reconcile balances; never blindly resend.

Stop on state integrity failure, provider gap, quote parity mismatch, unknown protocol change, simulation failure, abnormal fees/CU, signer alert or loss-limit breach.

Operational additions:

- The Prometheus endpoint is unauthenticated; bind it to loopback or a
  trusted network only.
- Finalized reconciliation is the independent state-integrity check; a
  divergence pauses quoting and rebuilds from confirmed HTTP.
- On ambiguous transaction status, the landing tracker records
  `Pending`/`NotFound`; it never resends blindly. Expired submissions are
  booked as a conservative loss.
- Dynamic priority fees and Jito tips are capped by
  `risk.max_priority_fee_lamports` / `risk.max_tip_lamports`; an unavailable
  fee source is a typed rejection, not a zero-fee guess.
- KMS/vault signer isolation is still open; the current backend is a local
  file keypair loaded only in live-submit policy.
