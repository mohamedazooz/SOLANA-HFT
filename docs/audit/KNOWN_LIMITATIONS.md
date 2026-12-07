# Known Limitations

- **Multi-hop live execution**: capped at 3 hops in engine; not all graph routes are sealable under tx v1 64-address limit.
- **Kamino market price age**: rejects when `fresh_price` exceeds configured seconds; reserve account WS updates must include price timestamp refresh.
- **Non-WSOL loan oracle**: requires Kamino reserve ratio or configured `loan_mint_raw_per_lamport`; missing oracle → quote cost rejection (`UnknownFeeInput`).
- **DEX SDK parity**: fixture tests cover Meteora/Raydium paths; not every mainnet pool variant has independent SDK comparison in CI.
- **OpenSSL on Windows**: full `cargo test --workspace` may require OpenSSL for `solana-secp256r1` dev-deps; Linux CI is authoritative.
- **Live mainnet submit**: disabled by default; not enabled in this audit branch.
- **Measured hot-path p99**: requires production-like WS load; unit tests only verify histogram export wiring.