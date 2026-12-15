#!/usr/bin/env python3
"""Enforce Cargo runtime and production-source dependency boundaries in SOLANA-HFT.

The source pass is intentionally a narrow Rust lexer for import statements:
it masks nested comments and string/char literals, then excludes cfg(test)
inline modules. Cargo metadata remains authoritative for runtime dependency
edges, while source imports catch accidental forbidden crate usage.
"""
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
    "arb-executor": NETWORK_DEPENDENCIES - {"ureq"},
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
    },
}

ALL_SOURCE_CRATE_ROOTS = set().union(*SOURCE_IMPORT_RULES.values())


def _blank(chars: list[str], start: int, end: int) -> None:
    """Replace a source span with spaces while preserving line boundaries."""
    for index in range(start, min(end, len(chars))):
        if chars[index] not in "\r\n":
            chars[index] = " "


def _raw_string_end(source: str, start: int) -> int | None:
    """Return the end of an r/br/cr raw string starting at start, if present."""
    if source.startswith(("br", "cr"), start):
        prefix_len = 2
    elif source.startswith("r", start):
        prefix_len = 1
    else:
        return None

    cursor = start + prefix_len
    while cursor < len(source) and source[cursor] == "#":
        cursor += 1
    if cursor >= len(source) or source[cursor] != '"':
        return None

    hashes = source[start + prefix_len:cursor]
    closing = '"' + hashes
    end = source.find(closing, cursor + 1)
    return len(source) if end < 0 else end + len(closing)


def _quoted_end(source: str, start: int, quote: str) -> int:
    """Return the end of a regular escaped string literal."""
    cursor = start + 1
    while cursor < len(source):
        char = source[cursor]
        if char == "\\":
            cursor += 2
            continue
        if char == quote:
            return cursor + 1
        if char in "\r\n" and quote == "'":
            break
        cursor += 1
    return min(cursor, len(source))


def _char_literal_end(source: str, start: int) -> int | None:
    """Recognize short char literals without mistaking Rust lifetimes for chars."""
    cursor = start + 1
    limit = min(len(source), start + 24)
    while cursor < limit and source[cursor] not in "\r\n":
        if source[cursor] == "\\":
            cursor += 2
            continue
        if source[cursor] == "'":
            return cursor + 1
        cursor += 1
    return None


def mask_comments_and_literals(source: str) -> str:
    """Mask Rust nested comments, raw strings, strings, and char literals."""
    chars = list(source)
    cursor = 0
    length = len(source)

    while cursor < length:
        if source.startswith("//", cursor):
            end = source.find("\n", cursor)
            end = length if end < 0 else end
            _blank(chars, cursor, end)
            cursor = end
            continue

        if source.startswith("/*", cursor):
            start = cursor
            depth = 1
            cursor += 2
            while cursor < length and depth:
                if source.startswith("/*", cursor):
                    depth += 1
                    cursor += 2
                elif source.startswith("*/", cursor):
                    depth -= 1
                    cursor += 2
                else:
                    cursor += 1
            _blank(chars, start, cursor)
            continue

        raw_end = _raw_string_end(source, cursor)
        if raw_end is not None:
            _blank(chars, cursor, raw_end)
            cursor = raw_end
            continue

        if source[cursor] == '"':
            end = _quoted_end(source, cursor, '"')
            _blank(chars, cursor, end)
            cursor = end
            continue

        if source[cursor] == "'":
            end = _char_literal_end(source, cursor)
            if end is not None:
                _blank(chars, cursor, end)
                cursor = end
                continue

        cursor += 1

    return "".join(chars)


_CFG_TEST_MODULE = re.compile(
    r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]"
    r"\s*(?:#\s*\[[^\]]*\]\s*)*"
    r"(?:(?:pub)(?:\([^)]*\))?\s+)?mod\s+[A-Za-z_]\w*\s*\{"
)


def mask_cfg_test_modules(source: str) -> str:
    """Exclude inline #[cfg(test)] modules from the production import scan."""
    chars = list(source)
    cursor = 0

    while True:
        match = _CFG_TEST_MODULE.search(source, cursor)
        if match is None:
            break
        opening = source.find("{", match.start(), match.end())
        depth = 0
        end = None
        for index in range(opening, len(source)):
            if source[index] == "{":
                depth += 1
            elif source[index] == "}":
                depth -= 1
                if depth == 0:
                    end = index + 1
                    break
        if end is None:
            cursor = match.end()
            continue
        _blank(chars, match.start(), end)
        cursor = end

    return "".join(chars)


def imported_crate_roots(source: str) -> set[str]:
    """Return known external crate roots used in Rust imports, excluding test modules."""
    production_source = mask_cfg_test_modules(mask_comments_and_literals(source))
    roots: set[str] = set()
    use_pattern = re.compile(
        r"(?ms)^\s*(?:(?:pub)(?:\([^)]*\))?\s+)?use\s+(.*?);"
    )
    for match in use_pattern.finditer(production_source):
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
        for crate_name in extern_pattern.findall(production_source)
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
            # deliberately excluded; production source scanning excludes cfg(test).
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
