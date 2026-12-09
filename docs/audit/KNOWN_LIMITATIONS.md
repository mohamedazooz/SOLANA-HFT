# Known Limitations

- **Multi-hop live execution**: capped at 3 hops in engine; not all graph routes are sealable under tx v1 64-address limit.
- **Kamino market price age**: rejects when `fresh_price` exceeds configured seconds; reserve account WS updates must include price timestamp refresh.
- **Non-WSOL loan oracle**: requires Kamino reserve ratio or configured `loan_mint_raw_per_lamport`; missing oracle → quote cost rejection (`UnknownFeeInput`).
- **DEX SDK parity**: fixture tests cover Meteora/Raydium paths; not every mainnet pool variant has independent SDK comparison in CI.
- **OpenSSL on Windows**: full `cargo test --workspace` may require OpenSSL for `solana-secp256r1` dev-deps; Linux CI is authoritative.
- **Live mainnet submit**: fail-closed — default is Shadow with
  `enable_live_submit=false` and `SignerBackend::Disabled`; live additionally
  requires `I_UNDERSTAND_LIVE_TRADING=1` plus an enabled signer and a live
  app mode (`crates/arb-config/src/validate.rs`). Canary exposure ceilings
  (`CANARY_MAX_*`) follow `APP_MODE` at every configuration path; conflicting
  `CONFIG_PROFILE`/`APP_MODE` combinations are rejected. A manual kill-switch
  stop (marker file) latches until an explicit operator clears it.
- **Measured hot-path p99**: requires production-like WS load; unit tests only verify histogram export wiring.