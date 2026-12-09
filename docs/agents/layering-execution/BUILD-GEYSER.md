# Building the Geyser (Yellowstone gRPC) bot leg

**Agent:** L2 — `layering-geyser-client` · **ADR:** [0004](../../adr/0004-multi-source-write-version-and-feed-merge.md)

## Commands

| Goal | Command |
|------|---------|
| Default (WS only; gRPC stub if `GRPC_ENDPOINT` set) | `cargo build -p bot --locked` |
| Linked Yellowstone subscriber | `cargo build -p bot --features geyser --locked` |
| Run with gRPC + WS | set `GRPC_ENDPOINT` / `GRPC_TOKEN` in env or config; use geyser binary |

## Dependency pin

`apps/bot/Cargo.toml` pins [yellowstone-grpc](https://github.com/rpcpool/yellowstone-grpc) tag **`v9.0.1+solana.2.3.8`** to match the workspace `solana-sdk` lock (~2.3.x). Older tags that require `solana-sdk 2.1.x` conflict with this repo.

## Windows developers

`yellowstone-grpc-proto` pulls **`protobuf-src`**, whose build script runs **`configure`** and needs a Unix **`sh`** on `PATH` (not PowerShell alone).

| Mitigation | Notes |
|------------|--------|
| **WSL / Ubuntu** | Recommended for local geyser builds |
| **Git for Windows** | Add `C:\Program Files\Git\bin` to `PATH`, then rebuild |
| **CI** | `.github/workflows/rust-ci.yml` uses `ubuntu-latest` with `--all-features` (includes `geyser`) |

Native **Windows** builds often fail even with Git `sh` (`protobuf-src` `configure` rejects MSVC/mingw `srcdir` paths). Use **WSL2** or rely on **GitHub Actions** for the first geyser compile.

**Without `geyser`:** the bot still runs; if `GRPC_ENDPOINT` is set, the worker logs that you must rebuild with `--features geyser`. WebSocket ingestion is unchanged.

## Runtime wiring

- Shared pubkey set: `Bot.grpc_tracked_keys` — seeded at bootstrap, updated from `cycle.rs` on discovery.
- Updates: `geyser_impl` → `normalize_yellowstone_update` → `ShardedAccountFeed` gRPC channel → ADR 0004 merge in ingest/state.

## Verification checklist

```text
cargo fmt --all -- --check
cargo check -p bot --locked
cargo check -p bot --features geyser --locked   # Linux or Windows + sh
cargo test --workspace --locked
```