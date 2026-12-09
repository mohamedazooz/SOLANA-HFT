#!/usr/bin/env python3
"""Merge KEY=value lines from argv[1] into argv[2] (in-place). For ops only."""
import pathlib
import sys

if len(sys.argv) != 3:
    raise SystemExit("usage: merge_env_keys.py <updates.env> <target.env>")

updates_path = pathlib.Path(sys.argv[1])
target_path = pathlib.Path(sys.argv[2])
updates = {}
for line in updates_path.read_text().splitlines():
    line = line.strip()
    if not line or line.startswith("#") or "=" not in line:
        continue
    key, value = line.split("=", 1)
    updates[key] = value

text = target_path.read_text()
out = []
seen = set()
for line in text.splitlines():
    if "=" in line and not line.strip().startswith("#"):
        key = line.split("=", 1)[0]
        if key in updates:
            out.append(f"{key}={updates[key]}")
            seen.add(key)
            continue
    out.append(line)
for key, value in updates.items():
    if key not in seen:
        out.append(f"{key}={value}")
target_path.write_text("\n".join(out) + "\n")
print(f"merged {len(updates)} keys into {target_path}")