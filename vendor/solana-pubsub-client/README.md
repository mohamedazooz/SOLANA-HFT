# Vendored Solana Pubsub Client Compatibility Patch

This directory contains `solana-pubsub-client` 2.3.13 from `anza-xyz/agave` tag `v2.3.13`, patched locally and selected through the root `[patch.crates-io]` override.

The patch normalizes the JavaScript-rounded `u64::MAX` `rentEpoch` sentinel in `accountNotification` JSON before typed deserialization for blocking and nonblocking account subscriptions. Ordinary epoch values are preserved. Focused regression tests cover both cases.

Upstream package metadata declares Apache-2.0. See https://www.apache.org/licenses/LICENSE-2.0.txt.
