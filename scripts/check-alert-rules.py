#!/usr/bin/env python3
"""Fail if an alert rule names a metric, label or label value ironbgpd lacks.

Prometheus accepts a rule about a metric that doesn't exist: it never fires. So
a metric renamed in the daemon would silence its alert, and nobody would know.
What exists is read from the calls that record metrics in crates/*/src.

Usage: check-alert-rules.py [RULES]    default: deploy/monitoring/ironbgp-alerts.yml
"""
import re
import sys
from pathlib import Path

root = Path(__file__).resolve().parent.parent
rules_path = Path(sys.argv[1]) if len(sys.argv) > 1 else root / "deploy/monitoring/ironbgp-alerts.yml"
# Labels Prometheus itself adds.
TARGET_LABELS = {"job", "instance"}


def sources():
    for path in sorted(root.glob("crates/*/src/**/*.rs")):
        if path.name == "tests.rs" or path.name.endswith("_tests.rs"):
            continue
        # Unit tests come last in a file; comments are not code.
        text = path.read_text().split("#[cfg(test)]\nmod ")[0]
        yield re.sub(r"(?m)^\s*//.*$", "", text)


code = list(sources())
constants = {}
for text in code:
    for name, value in re.findall(r'const (\w+): &str\s*=\s*"([^"]*)"', text):
        constants[name] = value
literals = {value for text in code for value in re.findall(r'"([\w-]+)"', text)}

# metric -> its kind and labels, from every counter!/gauge!/histogram! call.
metrics = {}
for text in code:
    for call in re.finditer(r"\b(counter|gauge|histogram)!\(", text):
        depth, end = 1, call.end()
        while depth and end < len(text):
            depth += {"(": 1, ")": -1}.get(text[end], 0)
            end += 1
        args = text[call.end():end - 1]
        first = re.match(r'\s*(?:"([^"]+)"|(?:\w+::)*(\w+))', args)
        name = first and (first[1] or constants.get(first[2]))
        if name:
            kind, labels = metrics.setdefault(name, (call[1], set()))
            labels.update(re.findall(r'"(\w+)"\s*=>', args))

problems, used = [], set()
# One block for each rule, comments dropped.
rules = re.sub(r"(?m)^\s*#.*$", "", rules_path.read_text())
blocks = re.split(r"(?m)^\s*- alert: ", rules)[1:]
for block in blocks:
    alert = block.split("\n", 1)[0].strip()
    expr = re.search(r"expr:(.*?)\n\s+(?:for|labels):", block, re.S)
    if not expr:
        problems.append(f"{alert}: no expr found")
        continue
    known = set(TARGET_LABELS)
    for name, matchers in re.findall(r"\b(ironbgpd?_\w+)(?:\{([^}]*)\})?", expr[1]):
        base = re.sub(r"_(bucket|count|sum)$", "", name)
        if name not in metrics and metrics.get(base, ("",))[0] == "histogram":
            name, extra = base, {"le"}
        else:
            extra = set()
        if name not in metrics:
            problems.append(f"{alert}: ironbgpd has no metric {name}")
            continue
        used.add(name)
        labels = metrics[name][1] | extra | TARGET_LABELS
        known |= labels
        for label, value in re.findall(r'(\w+)\s*(?:=~|!~|!=|=)\s*"([^"]*)"', matchers):
            if label not in labels:
                problems.append(f"{alert}: {name} has no label {label}")
            for one in value.split("|"):
                if one not in literals:
                    problems.append(f'{alert}: no {label}="{one}" in the source')
    for label in re.findall(r"\$labels\.(\w+)", block):
        if label not in known:
            problems.append(f"{alert}: its text uses the label {label}, which its metrics lack")

# A check that found nothing to check has not passed.
if len(used) < 10:
    problems.append(f"only {len(used)} metrics recognised in {rules_path}")
for problem in problems:
    print(f"error: {problem}", file=sys.stderr)
if problems:
    sys.exit(1)
print(f"alert rules ok: {len(blocks)} rules, {len(used)} metrics")
