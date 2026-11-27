# Security and Operations

Pin Rust toolchain, Solana/Agave SDK family, Anchor version, Meteora SDK commit, Kamino source commit, program IDs and IDL hashes. Avoid incompatible duplicate Solana SDK versions.

Modes: offline fixtures → read-only live feeds → shadow quote/simulate → capped canary after human approval → production after independent review.

No production keys in source, CI, fixtures or logs. Isolate signer from parser/feed process where practical. Run dependency audit and SBOM. On ambiguous transaction status, query signature and reconcile balances; never blindly resend.

Stop on state integrity failure, provider gap, quote parity mismatch, unknown protocol change, simulation failure, abnormal fees/CU, signer alert or loss-limit breach.
