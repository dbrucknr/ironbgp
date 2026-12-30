#!/usr/bin/env python3
"""Generates the handbook pages that are rendered from repository sources.

The sources stay where they are maintained, beside the code; this writes
derived pages into docs/src/gen/ (ignored by git), which docs/src/SUMMARY.md
lists. Run it before `mdbook build docs` (`just docs-build` and CI do):

- gen/rfc/*.md       RFC_REQUIREMENTS.md, every crates/<crate>/RFC.md, RFC_AUDIT.md
- gen/results/*.md   tools/ironbgp-stress/results/*.md, tools/ironbgp-loadtest/HEADTOHEAD.md,
                     and extracts of their "Headline", "Compared with other
                     open-source daemons" and "Caveats" sections
- gen/capacity.md    tables of tools/ironbgp-stress/results/capacity.csv
- gen/api.md         the gRPC reference, parsed from proto/ironbgp/v1/*.proto

Relative links in a rendered file are rewritten: to the generated page when
the target is rendered too, otherwise to the file on GitHub. A link whose
target does not exist is left as it is, so the book's link check fails on it.
"""

import csv
import os
import re
import shutil
import sys
from collections import OrderedDict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "docs" / "src"
GEN = SRC / "gen"
GITHUB = "https://github.com/dbrucknr/ironbgp"
LINK = re.compile(r"(\]\()([^)\s]+)(\))")


def rendered_sources():
    """Repository path -> generated page path (relative to docs/src)."""
    pages = OrderedDict()
    pages["RFC_REQUIREMENTS.md"] = "gen/rfc/index.md"
    for rfc in sorted(ROOT.glob("crates/*/RFC.md")):
        pages[rfc.relative_to(ROOT).as_posix()] = f"gen/rfc/{rfc.parent.name}.md"
    pages["RFC_AUDIT.md"] = "gen/rfc/audit.md"
    pages["tools/ironbgp-stress/results/README.md"] = "gen/results/index.md"
    for report in sorted((ROOT / "tools" / "ironbgp-stress" / "results").glob("2*.md")):
        pages[f"tools/ironbgp-stress/results/{report.name}"] = f"gen/results/{report.name}"
    pages["tools/ironbgp-loadtest/HEADTOHEAD.md"] = "gen/results/headtohead.md"
    pages["tools/ironbgp-stress/results/capacity.csv"] = "gen/capacity.md"
    return pages


def rewrite_links(text, source, page, pages):
    """Rewrites relative links of `source` (repo path) for `page` (book path)."""
    source_dir = os.path.dirname(source)
    page_dir = os.path.dirname(page)

    def fix(match):
        target = match.group(2)
        if re.match(r"^[a-z][a-z0-9+.-]*:", target) or target.startswith("#"):
            return match.group(0)
        path, _, anchor = target.partition("#")
        repo_path = os.path.normpath(os.path.join(source_dir, path))
        suffix = f"#{anchor}" if anchor else ""
        if repo_path in pages:
            new = os.path.relpath(pages[repo_path], page_dir or ".") + suffix
        elif (ROOT / repo_path).is_dir():
            new = f"{GITHUB}/tree/main/{repo_path}{suffix}"
        elif (ROOT / repo_path).exists():
            new = f"{GITHUB}/blob/main/{repo_path}{suffix}"
        else:
            return match.group(0)
        return match.group(1) + new + match.group(3)

    out = []
    in_fence = False
    for line in text.splitlines():
        if re.match(r"^\s*(```|~~~)", line):
            in_fence = not in_fence
        out.append(line if in_fence else escape_brackets(LINK.sub(fix, line)))
    return "\n".join(out) + "\n"


# Square brackets that are not part of a link, such as a range "[4.13–4.19]":
# GitHub shows them as text, but the link checker reads them as a reference
# link with no definition. Escaping keeps the rendered text the same.
NOT_A_LINK = re.compile(r"(?<![\]\\!])\[([^\[\]]*)\](?![(\[:])")


def escape_brackets(line):
    """Escapes bracketed text that is not a link, outside inline code."""
    parts = re.split(r"(`+[^`]*`+)", line)
    return "".join(
        part if part.startswith("`") else NOT_A_LINK.sub(r"\\[\1\\]", part)
        for part in parts
    )


def banner(source):
    kind = "tree" if (ROOT / source).is_dir() else "blob"
    return (
        f"> Rendered from [`{source}`]({GITHUB}/{kind}/main/{source}) when the book "
        "is built. Edit that file, not this page.\n\n"
    )


def section(text, heading):
    """The body of the first `## heading` section, without its heading."""
    lines = text.splitlines()
    start = next((i for i, l in enumerate(lines) if l.strip() == f"## {heading}"), None)
    if start is None:
        return None
    end = next((i for i in range(start + 1, len(lines)) if lines[i].startswith("## ")), len(lines))
    return "\n".join(lines[start + 1 : end]).strip() + "\n"


def write(page, text):
    path = SRC / page
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def render_markdown(pages):
    for source, page in pages.items():
        if not source.endswith(".md"):
            continue
        text = (ROOT / source).read_text(encoding="utf-8")
        if "{{#" in text:
            sys.exit(f"{source} contains '{{{{#', which mdBook would treat as a directive")
        body = rewrite_links(text, source, page, pages)
        lines = body.splitlines(keepends=True)
        # Keep the source's title first, then the banner.
        if lines and lines[0].startswith("# "):
            write(page, lines[0] + "\n" + banner(source) + "".join(lines[1:]))
        else:
            write(page, banner(source) + body)


def render_extracts(pages):
    """Sections that the performance page includes. Links are rewritten for
    docs/src/performance/index.md, the page that includes them."""
    # The last field demotes the section's own headings by that many levels,
    # so that its `###` subsections sit under the page's `###` heading.
    extracts = [
        ("tools/ironbgp-stress/results/2026-12-22-remeasure.md", "Compared with other open-source daemons", "gen/extract/comparison-2026-12-22.md", 1),
        ("tools/ironbgp-stress/results/2026-12-22-remeasure.md", "Headline", "gen/extract/capacity-2026-12-22-headline.md", 0),
        ("tools/ironbgp-stress/results/2026-12-04-capacity-ipv4-ipv6.md", "Headline", "gen/extract/capacity-2026-12-04-headline.md", 0),
        ("tools/ironbgp-loadtest/HEADTOHEAD.md", "Findings", "gen/extract/headtohead-findings.md", 0),
        ("tools/ironbgp-loadtest/HEADTOHEAD.md", "Caveats", "gen/extract/headtohead-caveats.md", 0),
    ]
    for source, heading, out, demote in extracts:
        body = section((ROOT / source).read_text(encoding="utf-8"), heading)
        if body is None:
            sys.exit(f"{source} has no '## {heading}' section, which docs/src/performance/index.md includes")
        write(out, demote_headings(rewrite_links(body, source, "performance/index.md", pages), demote))


def demote_headings(text, levels):
    """Adds `levels` to the level of every heading outside a code fence."""
    if levels == 0:
        return text
    out = []
    in_fence = False
    for line in text.splitlines():
        if re.match(r"^\s*(```|~~~)", line):
            in_fence = not in_fence
        if not in_fence and re.match(r"^#{1,5} ", line):
            line = "#" * levels + line
        out.append(line)
    return "\n".join(out) + "\n"


CAPACITY_COLUMNS = [
    ("scenario", "Scenario"),
    ("tool", "Daemon"),
    ("family", "Family"),
    ("routes", "Routes"),
    ("peers", "Receivers"),
    ("extended_messages", "Ext. msgs"),
    ("sessions_first", "Sessions first"),
    ("runs", "Runs"),
    ("originate_wall_s", "Originate s"),
    ("bytes_per_route_originated", "Bytes/route originated"),
    ("dump_s", "Dump s"),
    ("rss_after_dump_mib", "RSS after dump MiB"),
    ("reset_s", "Reset s"),
    ("replay_until_full_s", "Replay s"),
    ("chg_api_p99_ms", "Mid-dump API p99 ms"),
    ("chg_vis_p99_ms", "Mid-dump visible at BIRD CLI p99 ms"),
    ("outcome", "Outcome"),
    ("notes", "Notes"),
]


def render_capacity():
    source = "tools/ironbgp-stress/results/capacity.csv"
    with open(ROOT / source, newline="", encoding="utf-8") as f:
        rows = list(csv.DictReader(f))
    missing = [c for c, _ in CAPACITY_COLUMNS if c not in rows[0]]
    if missing:
        sys.exit(f"{source} lacks columns {missing}")
    reports = sorted(p.name for p in (ROOT / "tools" / "ironbgp-stress" / "results").glob("2*.md"))
    groups = OrderedDict()
    for row in rows:
        key = (row["date"], row["daemon_commit"], row["harness_commit"], row["host"])
        groups.setdefault(key, []).append(row)

    out = ["# Capacity results (`capacity.csv`)\n", banner(source)]
    out.append(
        "Every row of the CSV, grouped by date, daemon commit, harness commit and host "
        "CPU. Times are seconds and memory MiB (`VmRSS`), medians over `Runs`. A dash "
        "means the metric was not reached or not measured. The \"visible at BIRD CLI\" "
        "column is read from the receiver's CLI, which answers late at 3M routes; "
        "wire latencies are only in the dated reports. What every column means: "
        "[CSV columns](results/index.md#csv-columns). "
        f"{len(rows)} rows.\n"
    )
    for (date, daemon, harness, host), group in sorted(groups.items(), key=lambda kv: kv[0], reverse=True):
        dated = [r for r in reports if r.startswith(date)]
        links = ", ".join(f"[{r}](results/{r})" for r in dated) or "no report"
        out.append(f"\n## {date}: daemon `{daemon}`, harness `{harness}`, {host}\n")
        out.append(f"Reports from that date: {links}.\n")
        out.append("| " + " | ".join(h for _, h in CAPACITY_COLUMNS) + " |")
        out.append("|" + "---|" * len(CAPACITY_COLUMNS))
        for row in group:
            cells = [(row.get(c) or "—").replace("|", "\\|") for c, _ in CAPACITY_COLUMNS]
            out.append("| " + " | ".join(cells) + " |")
    write("gen/capacity.md", "\n".join(out) + "\n")


# ── gRPC reference ─────────────────────────────────────────────────────────────

SCALARS = {
    "double", "float", "int32", "int64", "uint32", "uint64", "sint32", "sint64",
    "fixed32", "fixed64", "sfixed32", "sfixed64", "bool", "string", "bytes",
}


def parse_proto(text):
    """A small proto3 reader: services, messages (nested), enums, comments."""
    services, messages, enums = [], [], []
    stack = []  # (kind, record)
    comment = []
    statement = ""
    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("//"):
            body = re.sub(r"^///?", "", raw.strip())
            body = body[1:] if body.startswith(" ") else body
            if "──" in body:
                comment = []
            else:
                comment.append(body.rstrip())
            continue
        if not line:
            comment = []
            continue
        trailing = ""
        if "//" in line:
            line, trailing = line.split("//", 1)
            line, trailing = line.strip(), re.sub(r"^/?\s?", "", trailing).strip()
        statement = (statement + " " + line).strip()
        if not (statement.endswith("{") or statement.endswith(";") or statement.endswith("}")):
            continue
        stmt, statement = statement, ""
        doc = "\n".join(comment + ([trailing] if trailing else [])).strip()
        comment = []
        prefix = ".".join(r["name"] for k, r in stack if k in ("message", "enum"))
        if m := re.match(r"^service (\w+) \{$", stmt):
            rec = {"name": m.group(1), "doc": doc, "rpcs": []}
            services.append(rec)
            stack.append(("service", rec))
        elif m := re.match(r"^message (\w+) \{(\})?$", stmt):
            name = f"{prefix}.{m.group(1)}" if prefix else m.group(1)
            rec = {"name": name, "doc": doc, "fields": []}
            messages.append(rec)
            if not m.group(2):
                stack.append(("message", rec))
        elif m := re.match(r"^enum (\w+) \{$", stmt):
            name = f"{prefix}.{m.group(1)}" if prefix else m.group(1)
            rec = {"name": name, "doc": doc, "values": []}
            enums.append(rec)
            stack.append(("enum", rec))
        elif m := re.match(r"^oneof (\w+) \{$", stmt):
            stack.append(("oneof", {"name": m.group(1)}))
        elif stmt == "}":
            stack.pop()
        elif m := re.match(r"^rpc (\w+)\s*\(\s*(stream\s+)?([\w.]+)\s*\)\s*returns\s*\(\s*(stream\s+)?([\w.]+)\s*\)\s*;$", stmt):
            stack[-1][1]["rpcs"].append({
                "name": m.group(1), "req": m.group(3), "req_stream": bool(m.group(2)),
                "resp": m.group(5), "resp_stream": bool(m.group(4)), "doc": doc,
            })
        elif stack and stack[-1][0] == "enum" and (m := re.match(r"^(\w+)\s*=\s*(-?\d+)\s*;$", stmt)):
            stack[-1][1]["values"].append({"name": m.group(1), "number": m.group(2), "doc": doc})
        elif stack and stack[-1][0] in ("message", "oneof") and (
            m := re.match(
                r"^(repeated\s+|optional\s+)?(map<[^>]+>|[\w.]+)\s+(\w+)\s*=\s*(\d+)"
                r"\s*(\[\s*deprecated\s*=\s*true\s*\])?\s*;$",
                stmt,
            )
        ):
            owner = next(r for k, r in reversed(stack) if k == "message")
            oneof = stack[-1][1]["name"] if stack[-1][0] == "oneof" else None
            owner["fields"].append({
                "label": (m.group(1) or "").strip(), "type": m.group(2), "name": m.group(3),
                "number": m.group(4), "doc": doc, "oneof": oneof,
                "deprecated": bool(m.group(5)),
            })
        elif re.match(r"^(syntax|package|option|import|reserved)\b", stmt):
            pass
        else:
            sys.exit(f"gen-docs: cannot parse proto statement: {stmt!r}")
    if stack:
        sys.exit("gen-docs: unbalanced braces in proto")
    return services, messages, enums


def anchor(name):
    return re.sub(r"[^\w-]", "", name.lower())


def type_link(t, known):
    if t.startswith("map<"):
        inner = [x.strip() for x in t[4:-1].split(",")]
        return "map<" + ", ".join(type_link(x, known) for x in inner) + ">"
    if t in SCALARS:
        return f"`{t}`"
    short = t.split("ironbgp.v1.")[-1]
    if short in known:
        return f"[`{short}`](#{anchor(short)})"
    return f"`{t}`"


def cell(text):
    """A comment as one table cell. Wrapped lines are joined; a blank line
    starts a new paragraph and an indented line (a status-code list) a new
    line, so the lists stay readable."""
    out = ""
    for line in escape_brackets(text.replace("|", "\\|")).split("\n"):
        if not line.strip():
            out += "<br><br>"
        elif line.startswith(" "):
            indent = len(line) - len(line.lstrip(" "))
            out += "<br>" + "&nbsp;" * indent + line.strip()
        else:
            out += ("" if not out or out.endswith(">") else " ") + line.strip()
    return out or "—"


def paragraphs(text):
    """A comment outside a table: blank lines separate paragraphs; indented
    lines are kept as written."""
    out = []
    for line in text.split("\n"):
        out.append("    " + line if line.startswith("  ") else escape_brackets(line))
    return "\n".join(out) + "\n"


def render_api():
    protos = sorted((ROOT / "proto").rglob("*.proto"))
    out = ["# gRPC management API reference\n"]
    for proto in protos:
        rel = proto.relative_to(ROOT).as_posix()
        text = proto.read_text(encoding="utf-8")
        package = re.search(r"^package ([\w.]+);", text, re.M).group(1)
        services, messages, enums = parse_proto(text)
        known = {m["name"] for m in messages} | {e["name"] for e in enums}
        out.append(banner(rel))
        out.append(
            f"Package `{package}`. Every service, method, message and enum of the schema, with "
            "the schema's own comments. How to call it: [Management API](../dev/api.md).\n"
        )
        out.append("## Services\n")
        for s in services:
            out.append(f"### {s['name']}\n")
            if s["doc"]:
                out.append(paragraphs(s["doc"]))
            out.append("| Method | Request | Response | Description |\n|---|---|---|---|")
            for r in s["rpcs"]:
                req = ("stream " if r["req_stream"] else "") + type_link(r["req"], known)
                resp = ("stream " if r["resp_stream"] else "") + type_link(r["resp"], known)
                out.append(f"| `{r['name']}` | {req} | {resp} | {cell(r['doc'])} |")
            out.append("")
        out.append("## Messages\n")
        for m in messages:
            out.append(f"### {m['name']}\n")
            if m["doc"]:
                out.append(paragraphs(m["doc"]))
            if not m["fields"]:
                out.append("No fields.\n")
                continue
            out.append("| Field | Type | Number | Description |\n|---|---|---|---|")
            for f in m["fields"]:
                t = (f["label"] + " " if f["label"] else "") + type_link(f["type"], known)
                doc = (
                    ("**Deprecated.** " if f["deprecated"] else "")
                    + (f"One of `{f['oneof']}`. " if f["oneof"] else "")
                    + f["doc"]
                )
                out.append(f"| `{f['name']}` | {t} | {f['number']} | {cell(doc)} |")
            out.append("")
        out.append("## Enums\n")
        for e in enums:
            out.append(f"### {e['name']}\n")
            if e["doc"]:
                out.append(paragraphs(e["doc"]))
            out.append("| Value | Number | Description |\n|---|---|---|")
            for v in e["values"]:
                out.append(f"| `{v['name']}` | {v['number']} | {cell(v['doc'])} |")
            out.append("")
    write("gen/api.md", "\n".join(out) + "\n")


def main():
    if GEN.exists():
        shutil.rmtree(GEN)
    pages = rendered_sources()
    render_markdown(pages)
    render_extracts(pages)
    render_capacity()
    render_api()
    count = sum(1 for _ in GEN.rglob("*.md"))
    print(f"gen-docs: wrote {count} pages under {GEN.relative_to(ROOT)}")


if __name__ == "__main__":
    main()
