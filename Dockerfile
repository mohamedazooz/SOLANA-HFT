# Linux test image. solana-sdk links OpenSSL through solana-secp256r1-program.
# Debian libssl-dev satisfies that link. OpenSSL is not compiled from source.
FROM rust:1-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .
RUN cargo test --workspace -- --test-threads=8
