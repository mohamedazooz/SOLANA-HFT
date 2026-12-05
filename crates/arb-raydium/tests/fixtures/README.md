# Raydium CLMM Devnet fixtures

`raydium_devnet_pool2_bitmap_extension.bin` is the raw 1,832-byte `TickArrayBitmapExtension` account captured from Solana Devnet on 2026-12-04.

- Pool: `2FykG8wneJaep7cx3vurqWTKYp7mUXtHiAQfqcu3xRfq`
- Extension PDA: `EST8xJ95pY8RD4a7CRjGmyJ9vsh3UkUHNRJZDGXtEtvC`
- Owner / CLMM program: `DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH`
- Context slot: `529433751`
- Discriminator: `3c9624db61808b99`
- Bitmap contents: positive and negative extension bitmaps are empty in this captured account.

The unit test verifies PDA derivation, account owner, exact account size, discriminator decoding, and embedded pool identity. This fixture proves real-account decoding; it does not by itself prove a live swap traversing an initialized extension TickArray.
