# Accounts, PDAs and Bin Arrays

Use official generated types and PDA helpers from the pinned Meteora Rust SDK where possible. Validate owner, discriminator, expected data length and version before decoding.

Account families include LbPair, BinArray, bitmap extension, required oracle/fee state, X/Y mints, X/Y reserves and optional limit-order accounts. Public docs describe 70 bins per BinArray; verify signed index mapping and layout against the exact pinned version.

For swap direction and candidate amount, derive the needed BinArray pubkeys using official helpers, fetch/decode into a pubkey-keyed map, quote, and expand directionally if the quote requires more arrays. Bound the maximum arrays and reject if the transaction cannot fit.
