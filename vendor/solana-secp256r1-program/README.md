# Vendored secp256r1 precompile (no OpenSSL)

This directory replaces crates.io `solana-secp256r1-program` 2.2.4 through the root `[patch.crates-io]` override.

Upstream host builds verify the secp256r1 precompile with the `openssl` crate, which on Windows means compiling `openssl-sys` from C. Nothing in this workspace calls OpenSSL itself. `solana-sdk` reaches the precompile through `solana-precompiles::verify`.

The patch keeps that `verify` signature, the instruction offsets, and the low-S rule. ECDSA over NIST P-256 is done with RustCrypto `p256` 0.13.2 (SHA-256 prehash, compressed points, low-S signatures). The deprecated constructor takes an SEC1 EC private key in DER form, which is the byte string `sign_message` already accepted.

Upstream package metadata declares Apache-2.0. See https://www.apache.org/licenses/LICENSE-2.0.txt.
