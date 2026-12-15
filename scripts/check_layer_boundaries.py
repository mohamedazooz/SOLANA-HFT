#!/usr/bin/env python3
"""Enforce the SOLANA-HFT on-chain/off-chain crate dependency boundaries.

This checks direct runtime dependencies from cargo metadata (dev-dependencies
are intentionally excluded) and scans production Rust source for accidental
network-client imports in pure protocol/strategy/transaction layers.
"""
from __future__ import annotations

import json
import sys
from pathlib import Path

NETWORK_CLIENTS = {
    "solana-client",
    "solana-pubsub-client",
    "ureq",
    "reqwest",
    "tokio-tungstenite",
    "yellowstone-grpc-proto",
    "arb-provider",
    "arb-ingestion",
}
PROTOCOL_CRATES = {
    "arb-protocol-interface",
    "arb-meteora-dlmm",
    "arb-damm-v2",
    "arb-raydium",
    "arb-kamino-klend",
}
STRATEGY_IMPLEMENTATION_CRATES = {
    "arb-meteora-dlmm",
    "arb-damm-v2",
    "arb-raydium",
    "arb-kamino-klend",
}
RULES = {
    **{name: NETWORK_CLIENTS for name in PROTOCOL_CRATES},
    "arb-strategy": NETWORK_CLIENTS | STRATEGY_IMPLEMENTATION_CRATES,
    "arb-tx": NETWORK_CLIENTS,
    "arb-executor": {
        "solana-client",
        "solana-pubsub-client",
        "reqwest",
        "tokio-tungstenite",
        "yellowstone-grpc-proto",
        "arb-provider",
        "arb-ingestion",
    },
}
SOURCE_TOKENS = (
    "solana_client::",
    "solana_pubsub_client::",
    "PubsubClient",
    "RpcClient",
    "ureq::",
    "reqwest::",
    "tokio_tungstenite::",
)


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: check_layer_boundaries.py <cargo-metadata.json>", file=sys.stderr)
        return 2
    metadata = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
    packages = {package["name"]: package for package in metadata.get("packages", [])}
    errors: list[str] = []

    for package_name, forbidden in RULES.items():
        package = packages.get(package_name)
        if package is None:
            errors.append(f"required workspace package is missing: {package_name}")
            continue
        for dependency in package.get("dependencies", []):
            # Cargo metadata uses kind=None for normal dependencies and "dev"
            # or "build" for non-runtime dependency edges.
            if dependency.get("kind") is None and dependency["name"] in forbidden:
                errors.append(
                    f"{package_name} has forbidden runtime dependency "
                    f"{dependency['name']} ({dependency.get('rename') or dependency['name']})"
                )

    for package_name in PROTOCOL_CRATES | {"arb-strategy", "arb-tx"}:
        package = packages.get(package_name)
        if package is None:
            continue
        source_root = Path(package["manifest_path"]).parent / "src"
        if not source_root.exists():
            continue
        for source in source_root.rglob("*.rs"):
            content = source.read_text(encoding="utf-8")
            for token in SOURCE_TOKENS:
                if token in content:
                    errors.append(
                        f"{package_name} production source imports network client token "
                        f"{token!r} in {source}"
                    )

    if errors:
        print("ON-CHAIN/OFF-CHAIN LAYER BOUNDARY CHECK FAILED:")
        for error in errors:
            print(f" - {error}")
        return 1

    print(
        "On-chain/off-chain layer boundaries passed: protocol adapters, "
        "strategy and transaction composition remain transport-independent; "
        "network orchestration stays outside those layers."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
