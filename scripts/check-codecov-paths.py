#!/usr/bin/env python3
"""Fail if a workspace crate is not covered by exactly one codecov.yml path list.

codecov.yml splits coverage into "daemon and libraries" (product) and "test
tooling". The lists are directories: shipped crates live in crates/, test and
development tooling in tools/ (DECISIONS.md ADR-060). Each crate must fall
under exactly one list: a crate in neither is counted in the overall total but
in no component, which is how the README badge drifted down unnoticed when
pathvector-lab was added. So every crate must live under crates/ or tools/.
"""
import re
import sys
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parent.parent
workspace = tomllib.loads((root / "Cargo.toml").read_text())["workspace"]
excluded = {root / e for e in workspace.get("exclude", [])}

# Expand the member globs the way Cargo does: every matching directory that
# holds a Cargo.toml, less the excluded ones.
members = []
for pattern in workspace["members"]:
    for path in sorted(root.glob(pattern)):
        if path.is_dir() and (path / "Cargo.toml").is_file() and path not in excluded:
            members.append(path.relative_to(root).as_posix())
# A crate directory at the top level is outside both lists even if it is not
# (yet) a member.
strays = [
    p.name for p in sorted(root.iterdir())
    if p.is_dir() and (p / "Cargo.toml").is_file() and p.relative_to(root).as_posix() not in members
]

lists = {}
current = None
for line in (root / "codecov.yml").read_text().splitlines():
    anchor = re.search(r"paths:\s*&(\w+)", line)
    if anchor:
        current = lists.setdefault(anchor.group(1), set())
        continue
    item = re.match(r'\s*-\s*"([^"*]+)/\*\*"\s*$', line)
    if current is not None and item:
        current.add(item.group(1))
    elif current is not None and line.strip() and not line.strip().startswith("#"):
        current = None

expected = {"product_paths", "tooling_paths"}
if set(lists) != expected:
    sys.exit(f"codecov.yml: expected path anchors {sorted(expected)}, found {sorted(lists)}")

LAYOUT = (
    "every crate must live under crates/ (shipped in the released binaries) or "
    "tools/ (test and development tooling), which codecov.yml's product_paths "
    "and tooling_paths cover"
)

errors = []
for crate in members:
    found = [
        name for name, paths in lists.items()
        if any(crate == p or crate.startswith(p + "/") for p in paths)
    ]
    if len(found) != 1:
        where = "neither list" if not found else "both lists"
        errors.append(f"{crate} is in {where}; {LAYOUT}")
for crate in strays:
    errors.append(f"{crate}/ is a crate at the top level; {LAYOUT}")
for name, paths in lists.items():
    for p in sorted(paths):
        if not (root / p).is_dir():
            errors.append(f"{name} lists {p}/**, which does not exist")

if errors:
    print("codecov.yml does not match the workspace:", *errors, sep="\n  ")
    sys.exit(1)
print(f"codecov.yml covers all {len(members)} workspace crates")
