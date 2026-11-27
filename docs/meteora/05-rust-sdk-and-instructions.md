# Rust SDK and Swap Instructions

Meteora's Rust integration guide documents `commons` helpers for account decoding, PDA derivation, BinArray selection, exact-in/exact-out quotes, Token-2022 support and integration tests.

Pin a repository commit. Use official generated types, decode accounts, derive arrays, quote with complete pair/bin/bitmap/clock/mint state, then build the current swap instruction with exact accounts. Include Token-2022 remaining accounts and matching metadata where required. Set strict `min_amount_out`.

The off-chain Rust library is not automatically an on-chain CPI dependency. Study the CPI guide separately and verify supported interfaces.
