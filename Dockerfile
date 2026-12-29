# Multi-stage build for the `bot` binary only.
#
# Strategy: plain multi-stage (builder -> slim runtime), NOT cargo-chef.
# Justification: cargo-chef would add a recipe/cook stage and a second
# lockfile-sensitive layer for little benefit here — this workspace has many
# path/git members and a build that must succeed identically for `bot`
# alone; a plain cached layer over manifests + sources (standard Docker
# layer caching) avoids chef's extra failure modes (recipe drift when
# members like apps/notifier are added) without slowing the common case
# materially. Revisit if CI build times become the bottleneck.
#
# Toolchain: workspace rust-version is "1.93" (root Cargo.toml,
# [workspace.package]). `rust:1-bookworm` resolves to the latest stable
# 1.x on bookworm, which satisfies >= 1.93. Pin to `rust:1.93-bookworm`
# only if reproducible-builder policy requires an exact patch version;
# floating 1.x is the deliberate choice here so security patches flow in.
#
# solana-sdk links OpenSSL through solana-secp256r1-program (see the
# original single-stage image note); libssl-dev satisfies the builder link.
# OpenSSL is not compiled from source.

FROM rust:1-bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .
# Builds the `bot` package binary ([[bin]] name = "bot" in apps/bot/Cargo.toml).
# --locked keeps the committed lockfile authoritative.
RUN cargo build --release --locked -p bot

# --- Runtime -------------------------------------------------------------
# debian-slim (not distroless): the bot links system OpenSSL via the Solana
# SDK stack, so keep the same glibc/OpenSSL ABI family as the builder while
# still shipping only the binary + CA certificates. No toolchain, no sources.
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system bot \
    && useradd --system --gid bot --uid 10001 --home-dir /app bot \
    && mkdir -p /app/data \
    && chown -R bot:bot /app

WORKDIR /app
COPY --from=builder /src/target/release/bot /usr/local/bin/bot

# No secrets, no env values, and no keys are baked into this image.
# Configuration is supplied at run time (env / mounted config); live
# submission additionally requires the separate human-approval gates
# documented in docs/ops/SHADOW_DEPLOYMENT.md.
USER bot
ENTRYPOINT ["/usr/local/bin/bot"]
