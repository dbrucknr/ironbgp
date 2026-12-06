#!/usr/bin/env python3
"""Fail if a workspace crate is missing from codecov.yml's path lists.

codecov.yml splits coverage into "daemon and libraries" (product) and "test
tooling". Each crate must be in exactly one list: a crate in neither is
counted in the overall total but in no component, which is how the README
badge drifted down unnoticed when pathvector-lab was added.
"""
import re
import sys
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parent.parent
members = tomllib.loads((root / "Cargo.toml").read_text())["workspace"]["members"]

lists = {}
current = None
for line in (root / "codecov.yml").read_text().splitlines():
    anchor = re.search(r"paths:\s*&(\w+)", line)
    if anchor:
        current = lists.setdefault(anchor.group(1), set())
        continue
    item = re.match(r'\s*-\s*"([^"/]+)/\*\*"\s*$', line)
    if current is not None and item:
        current.add(item.group(1))
    elif current is not None and line.strip() and not line.strip().startswith("#"):
        current = None

expected = {"product_paths", "tooling_paths"}
if set(lists) != expected:
    sys.exit(f"codecov.yml: expected path anchors {sorted(expected)}, found {sorted(lists)}")

errors = []
for crate in members:
    found = [name for name, paths in lists.items() if crate in paths]
    if len(found) != 1:
        where = "neither list" if not found else "both lists"
        errors.append(f"{crate} is in {where}; add it to exactly one of product_paths or tooling_paths")
for name, paths in lists.items():
    for p in sorted(paths):
        if not (root / p).is_dir():
            errors.append(f"{name} lists {p}/**, which does not exist")

if errors:
    print("codecov.yml does not match the workspace:", *errors, sep="\n  ")
    sys.exit(1)
print(f"codecov.yml covers all {len(members)} workspace crates")
