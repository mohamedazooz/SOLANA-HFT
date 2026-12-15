#!/usr/bin/env python3
"""Enforce dependency and source-import boundaries between SOLANA-HFT layers."""
from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any

NETWORK_DEPENDENCIES = {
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
RULES: dict[str, set[str]] = {
    **{name: NETWORK_DEPENDENCIES for name in PROTOCOL_CRATES},
    "arb-strategy": NETWORK_DEPENDENCIES | STRATEGY_IMPLEMENTATION_CRATES,
    "arb-tx": NETWORK_DEPENDENCIES,
    # ureq is intentionally allowed here: arb-executor owns Jito Block Engine
    # HTTP dispatch. Account ingestion and RPC transports remain outside it.
    "arb-executor": NETWORK_DEPENDENCIES
    - {"ureq"},
}
SOURCE_IMPORT_RULES: dict[str, set[str]] = {
    **{
        name: {
            "solana_client",
            "solana_pubsub_client",
            "ureq",
            "reqwest",
            "tokio_tungstenite",
            "yellowstone_grpc_proto",
            "arb_provider",
            "arb_ingestion",
        }
        for name in PROTOCOL_CRATES
    },
    "arb-strategy": {
        "solana_client",
        "solana_pubsub_client",
        "ureq",
        "reqwest",
        "tokio_tungstenite",
        "yellowstone_grpc_proto",
        "arb_provider",
        "arb_ingestion",
        "arb_meteora_dlmm",
        "arb_damm_v2",
        "arb_raydium",
        "arb_kamino_klend",
    },
    "arb-tx": {
        "solana_client",
        "solana_pubsub_client",
        "ureq",
        "reqwest",
        "tokio_tungstenite",
        "yellowstone_grpc_proto",
        "arb_provider",
        "arb_ingestion",
    },
    "arb-executor": {
        "solana_client",
        "solana_pubsub_client",
        "reqwest",
        "tokio_tungstenite",
        "yellowstone_grpc_proto",
        "arb_provider",
        "arb_ingestion",
        # AccountUpdate is referenced only by #[cfg(test)] engine fixtures;
        # runtime dependency enforcement above still rejects it in Cargo.
    },
}


ALL_SOURCE_CRATE_ROOTS = set().union(*SOURCE_IMPORT_RULES.values())


def imported_crate_roots(source: str) -> set[str]:
    """Return only known external crate roots used in Rust imports."""
    without_block_comments = re.sub(r"/\*.*?\*/", " ", source, flags=re.DOTALL)
    without_line_comments = re.sub(r"(?m)^\s*//.*$", " ", without_block_comments)
    roots: set[str] = set()
    use_pattern = re.compile(
        r"(?ms)^\s*(?:(?:pub)(?:\([^)]*\))?\s+)?use\s+(.*?);"
    )
    for match in use_pattern.finditer(without_line_comments):
        tree = match.group(1)
        roots.update(
            crate_name
            for crate_name in ALL_SOURCE_CRATE_ROOTS
            if re.search(
                rf"(?<![A-Za-z0-9_]){re.escape(crate_name)}(?=\s*(?:::|\bas\b|$|,))",
                tree,
            )
        )
    extern_pattern = re.compile(
        r"(?m)^\s*extern\s+crate\s+([A-Za-z_][A-Za-z0-9_]*)"
    )
    roots.update(
        crate_name
        for crate_name in extern_pattern.findall(without_line_comments)
        if crate_name in ALL_SOURCE_CRATE_ROOTS
    )
    return roots


def check_metadata(metadata: dict[str, Any]) -> list[str]:
    packages = {
        package["name"]: package
        for package in metadata.get("packages", [])
        if isinstance(package, dict) and isinstance(package.get("name"), str)
    }
    errors: list[str] = []

    for package_name, forbidden in RULES.items():
        package = packages.get(package_name)
        if package is None:
            errors.append(f"required workspace package is missing: {package_name}")
            continue
        for dependency in package.get("dependencies", []):
            # kind=None is a normal runtime dependency. Dev/build edges are
            # deliberately excluded so fixtures can compare against venue SDKs.
            if dependency.get("kind") is None and dependency.get("name") in forbidden:
                alias = dependency.get("rename") or dependency["name"]
                errors.append(
                    f"{package_name} has forbidden runtime dependency "
                    f"{dependency['name']} (import name: {alias})"
                )

    for package_name, forbidden_imports in SOURCE_IMPORT_RULES.items():
        package = packages.get(package_name)
        if package is None:
            continue
        source_root = Path(package["manifest_path"]).parent / "src"
        if not source_root.is_dir():
            errors.append(f"{package_name} source directory is missing: {source_root}")
            continue
        for source_path in sorted(source_root.rglob("*.rs")):
            try:
                source_text = source_path.read_text(encoding="utf-8")
            except OSError as exc:
                errors.append(f"cannot read Rust source {source_path}: {exc}")
                continue
            forbidden = imported_crate_roots(source_text) & forbidden_imports
            for crate_name in sorted(forbidden):
                errors.append(
                    f"{package_name} imports forbidden crate {crate_name!r} "
                    f"in {source_path}"
                )
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Check SOLANA-HFT on-chain/off-chain crate boundaries."
    )
    parser.add_argument("metadata", type=Path, help="cargo metadata JSON file")
    args = parser.parse_args(argv)

    if not args.metadata.is_file():
        print(f"error: Cargo metadata file does not exist: {args.metadata}", file=sys.stderr)
        return 2
    try:
        metadata = json.loads(args.metadata.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        print(f"error: cannot read valid Cargo metadata from {args.metadata}: {exc}", file=sys.stderr)
        return 2
    if not isinstance(metadata, dict) or not isinstance(metadata.get("packages"), list):
        print("error: Cargo metadata must be a JSON object with a packages array", file=sys.stderr)
        return 2

    errors = check_metadata(metadata)
    if errors:
        print("ON-CHAIN/OFF-CHAIN LAYER BOUNDARY CHECK FAILED:")
        for error in errors:
            print(f" - {error}")
        return 1

    print(
        "PASS: protocol adapters, strategy, transaction composition, and executor "
        "respect their declared transport/dependency boundaries."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
