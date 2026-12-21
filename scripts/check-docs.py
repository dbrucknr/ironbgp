#!/usr/bin/env python3
"""Checks the handbook in docs/src against the repository it describes.

mdBook's link checker (mdbook-linkcheck2) covers links between book pages
but not their #anchors. This covers that, and what the checker cannot see
because the book links to repository files on GitHub instead of copying them:

1. Every link to https://github.com/dbrucknr/ironbgp/{blob,tree}/main/<path>
   names a path that exists in this checkout, and an #anchor on a Markdown
   file names one of its headings (GitHub's heading slugs). An #anchor on a
   link between book pages names a heading of that page (mdBook's ids are
   formed the same way for the headings used here).
2. Every `just <recipe>` quoted in code names a recipe the Justfile defines.
3. Every single-line `run:` command in .github/workflows/ci.yml that invokes
   cargo appears verbatim in the book, so a change to CI's commands has to
   update the command reference too.
4. The pages scripts/gen-docs.py renders under docs/src/gen are present and
   complete: every page of the book, generated or written, is in SUMMARY.md;
   every crate's RFC.md has its page; the API reference has one row per `rpc`
   in proto/ and a heading per message and enum; the capacity page has one row
   per row of capacity.csv.
5. Every decimal figure the performance page states in its own text appears in
   the result files it summarises, so a figure cannot be typed in by hand.
6. Every {{#include}} names a file that exists and, for a named anchor, a
   file that holds that ANCHOR.
7. If the book has been built (docs/book/html), every relative link and asset
   in the HTML resolves to a file and every #fragment to an id in it.
8. Every test the RFC compliance documents cite (each crate's RFC.md,
   RFC_REQUIREMENTS.md, RFC_AUDIT.md) is defined in the workspace, so a
   renamed or deleted test cannot go on being cited as evidence. See
   citation_checks.

Run scripts/gen-docs.py first, then this, from anywhere. Exits 1 on any
failure.
"""

import csv
import os
import re
import sys
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parent.parent
BOOK = ROOT / "docs" / "src"
REPO_LINK = re.compile(
    r"https://github\.com/dbrucknr/ironbgp/(?:blob|tree)/main/([^\s)#>\"']*)(?:#([^\s)>\"']*))?"
)
# A link between book pages: `](page.md)`, `](page.md#anchor)` or `](#anchor)`.
BOOK_LINK = re.compile(r"\]\((?![a-z]+:)([^)\s#]*\.md)?(?:#([^)\s]+))?\)")
FENCE = re.compile(r"^\s*(```|~~~)")
INLINE_CODE = re.compile(r"`([^`]+)`")
JUST_USE = re.compile(r"(?:^|[\s(|;&])just ([a-z][a-z0-9_-]*)")
RECIPE = re.compile(r"^([A-Za-z_][\w-]*)\b[^:\n]*:(?!=)")
CI_CARGO_RUN = re.compile(r"^\s*(?:- )?run: (.*\bcargo .*)$")
GEN = BOOK / "gen"
INCLUDE = re.compile(r"\{\{#include ([^}\s]+)\}\}")
SUMMARY_LINK = re.compile(r"\]\(([^)\s]+\.md)\)")
PROTO_RPC = re.compile(r"^\s*rpc\s+(\w+)", re.M)
PROTO_TYPE = re.compile(r"^\s*(?:message|enum)\s+(\w+)", re.M)
DECIMAL = re.compile(r"(?<![\w.])\d+\.\d+(?![\w.])")
# The page whose own figures must come from the result files, and those files.
PERFORMANCE_PAGE = BOOK / "performance" / "index.md"
RESULT_SOURCES = ["tools/ironbgp-stress/results", "tools/ironbgp-loadtest/HEADTOHEAD.md"]


def slugify(heading: str) -> str:
    """GitHub's anchor for a Markdown heading's text."""
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", heading)
    text = text.replace("`", "").strip().lower()
    text = re.sub(r"[^\w\- ]", "", text)
    return text.replace(" ", "-")


def anchors(markdown: Path) -> set:
    seen = {}
    result = set()
    in_fence = False
    for line in markdown.read_text(encoding="utf-8").splitlines():
        if FENCE.match(line):
            in_fence = not in_fence
            continue
        if in_fence:
            continue
        match = re.match(r"^(#{1,6})\s+(.*?)\s*#*\s*$", line)
        if not match:
            continue
        slug = slugify(match.group(2))
        count = seen.get(slug, 0)
        seen[slug] = count + 1
        result.add(slug if count == 0 else f"{slug}-{count}")
    return result


def code_fragments(text: str):
    """Fenced code lines and inline code spans of a Markdown page."""
    in_fence = False
    for line in text.splitlines():
        if FENCE.match(line):
            in_fence = not in_fence
            continue
        if in_fence:
            yield line
        else:
            yield from INLINE_CODE.findall(line)


def generated_checks(pages, included_in) -> list:
    if not GEN.is_dir():
        return [f"{GEN.relative_to(ROOT)} is missing: run scripts/gen-docs.py first"]
    errors = []

    summary = BOOK / "SUMMARY.md"
    listed = {
        (BOOK / link).resolve()
        for link in SUMMARY_LINK.findall(summary.read_text(encoding="utf-8"))
    }
    for page in pages:
        if page == summary or page.resolve() in included_in:
            continue
        if page.resolve() not in listed:
            errors.append(f"{page.relative_to(ROOT)} is not in SUMMARY.md")

    for rfc in sorted(ROOT.glob("crates/*/RFC.md")):
        page = GEN / "rfc" / f"{rfc.parent.name}.md"
        if not page.exists():
            errors.append(f"{rfc.relative_to(ROOT)} has no rendered page {page.relative_to(ROOT)}")

    api = GEN / "api.md"
    api_text = api.read_text(encoding="utf-8") if api.exists() else ""
    services = api_text.split("## Services", 1)[-1].split("\n## ", 1)[0]
    methods = re.findall(r"^\| `(\w+)` \|", services, re.M)
    proto_text = "".join(
        p.read_text(encoding="utf-8") for p in sorted((ROOT / "proto").rglob("*.proto"))
    )
    rpcs = PROTO_RPC.findall(proto_text)
    if sorted(methods) != sorted(rpcs):
        errors.append(
            f"gen/api.md lists {len(methods)} methods, the proto defines {len(rpcs)} rpcs: "
            f"missing {sorted(set(rpcs) - set(methods))}, extra {sorted(set(methods) - set(rpcs))}"
        )
    # Nested types are headed with their qualified name, e.g. AsSegment.Type.
    headings = re.findall(r"^#{2,6} (\S+)$", api_text, re.M)
    for name in PROTO_TYPE.findall(proto_text):
        if not any(h == name or h.endswith("." + name) for h in headings):
            errors.append(f"gen/api.md has no heading for {name}")

    capacity_csv = ROOT / "tools" / "ironbgp-stress" / "results" / "capacity.csv"
    with capacity_csv.open(encoding="utf-8", newline="") as f:
        csv_rows = sum(1 for _ in csv.reader(f)) - 1
    capacity = GEN / "capacity.md"
    rows = []
    if capacity.exists():
        rows = [
            line
            for line in capacity.read_text(encoding="utf-8").splitlines()
            if line.startswith("| ") and not line.startswith("| Scenario ")
        ]
    if len(rows) != csv_rows:
        errors.append(f"gen/capacity.md has {len(rows)} rows, capacity.csv {csv_rows}")
    return errors


class _HtmlLinks(HTMLParser):
    def __init__(self):
        super().__init__()
        self.links, self.ids = [], set()

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if attrs.get("id"):
            self.ids.add(attrs["id"])
        for key in ("href", "src"):
            if attrs.get(key):
                self.links.append(attrs[key])


def html_checks() -> list:
    """Every relative link and asset in the built site resolves to a file, and
    every #fragment to an id there. Source-level checks cannot see what mdBook
    does to a link (it once turned README.md into a README.html that did not
    exist). Skipped when the book has not been built."""
    site = ROOT / "docs" / "book" / "html"
    if not site.is_dir():
        return []
    parsed = {}

    def parse(path):
        if path not in parsed:
            parser = _HtmlLinks()
            parser.feed(path.read_text(encoding="utf-8", errors="replace"))
            parsed[path] = parser
        return parsed[path]

    errors = []
    for page in sorted(site.rglob("*.html")):
        if page.name in ("print.html", "404.html"):
            continue  # every page again; and links absolute to the site root
        for link in parse(page).links:
            if re.match(r"^([a-z][a-z0-9+.-]*:|//|/)", link):
                continue
            path, _, fragment = unquote(link).partition("#")
            target = (page.parent / path).resolve() if path else page
            if target.is_dir():
                target = target / "index.html"
            name = page.relative_to(site)
            if not target.exists():
                errors.append(f"site {name}: {link} does not exist")
            elif fragment and target.suffix == ".html" and fragment not in parse(target).ids:
                errors.append(f"site {name}: {link} has no id #{fragment}")
    return errors


def figure_checks() -> list:
    sources = ""
    for name in RESULT_SOURCES:
        path = ROOT / name
        for file in sorted(path.rglob("*")) if path.is_dir() else [path]:
            if file.is_file():
                sources += file.read_text(encoding="utf-8")
    errors = []
    for line in PERFORMANCE_PAGE.read_text(encoding="utf-8").splitlines():
        if INCLUDE.search(line):
            continue
        for figure in DECIMAL.findall(line):
            if not re.search(rf"(?<![\d.]){re.escape(figure)}(?!\d)", sources):
                errors.append(
                    f"{PERFORMANCE_PAGE.relative_to(ROOT)} states {figure}, "
                    "which no result file contains"
                )
    return errors


def lab_build_checks() -> list:
    """The soak measures the daemon (latency, memory, the dashboard's pump and
    lock figures), so its image must be a release build: the Dockerfile
    defaults to debug, and a debug daemon's figures describe the build, not
    the daemon (TESTING.md lesson 14). Every `docker build` of the ironbgpd
    stage in the `lab-soak` recipes must ask for the release profile."""
    justfile = ROOT / "Justfile"
    recipes, current = {}, None
    for line in justfile.read_text(encoding="utf-8").splitlines():
        m = re.match(r"^([a-z][\w-]*)\b[^=]*:(?!=)", line)
        if m:
            current = m.group(1)
            recipes[current] = []
        elif current and line.startswith((" ", "\t")):
            recipes[current].append(line)
    errors = []
    for name in ("lab-soak", "lab-soak-controls"):
        builds = [l for l in recipes.get(name, []) if "docker build" in l and "ironbgpd" in l]
        if not builds:
            errors.append(f"Justfile: recipe {name} has no `docker build` of ironbgpd")
        errors += [
            f"Justfile: {name}: `{l.strip()}` lacks --build-arg CARGO_PROFILE=release"
            for l in builds
            if "CARGO_PROFILE=release" not in l
        ]
    return errors


# Rust items a citation may name. A name that starts with `test_` or `prop_`
# must be a function; any other must be a function, module, source file,
# struct field, local binding or string literal (a metric or config key), or a
# protobuf field.
RUST_FN = re.compile(r"\bfn\s+([A-Za-z_]\w*)")
RUST_OTHER = [
    re.compile(r"\bmod\s+([a-z_]\w*)"),
    re.compile(r"^\s*(?:pub(?:\([\w:]+\))?\s+)?([a-z_]\w*)\s*:\s*[A-Za-z&(\[]", re.M),
    re.compile(r"\blet\s+(?:mut\s+)?([a-z_]\w*)"),
    re.compile(r"\"([a-z_][a-z0-9_]*)\""),
]
PROTO_FIELD = re.compile(r"\b([a-z_]\w*)\s*=\s*\d+;")
# What a citation of a test looks like: `test_x`/`prop_x`, or a snake_case
# name of three or more words; optionally module-qualified, with a trailing
# `*` (any function with that prefix) or a `{a, b}` group.
TEST_NAME = re.compile(r"(?:test|prop)_[a-z0-9_]+|[a-z][a-z0-9]*(?:_[a-z0-9]+){2,}")
# Names cited on purpose although nothing in the workspace defines them, per
# document: the history of a fix (the test or function it replaced), code
# outside this repository, a proposal. An entry for an RFC.md must still be
# cited, so the list cannot outlive what it excuses. RFC_AUDIT.md is an
# append-only log, which open pull requests add to, so its entries may come
# before the text that cites them.
CITATION_ALLOWLIST = {
    # The status key's placeholder in every RFC.md.
    "*": {"test_name"},
    "RFC_AUDIT.md": {
        # History: tests and functions as they were when the finding was made.
        "cache_reset_mid_stream_triggers_full_resync_on_same_connection",
        "duplicate_gr_capabilities_do_not_panic_and_first_wins",
        "zero_gr_then_nonzero_gr_uses_first_nonzero",
        "extract_gr_capability",
        "selection_deferral_tests",
        "header_error_notification",
        "is_valid_next_hop_v4",
        "mrai_passes_after_window_elapsed",
        "mrai_suppresses_ebgp_announcement_within_window",
        "set_extended_message",
        "should_close_outbound",
        "spawn_config_r_bit_set_within_restart_window",
        "test_broadcast_bgp_id_rejected",
        "test_multicast_bgp_id_rejected",
        "test_build_local_capabilities_f_bit_true_when_stable",
        "test_collision_in_open_confirm_peer_bgp_id_higher_rejects_incoming",
        "test_rfc7606_missing_mandatory_resets_session",
        "test_rr_originator_id_falls_back_to_local_bgp_id_when_peer_bgp_id_unknown",
        # A proposal that was not built.
        "is_confederation_member",
        # Outside this repository: BIRD, and the Linux kernel.
        "bgp_decode_attrs",
        "fib_table_delete",
        # The pilot-profile pass (PR #685) records the stale citations it
        # found, by name; and a setting's row label in docs/src/deploy/pilot.md.
        "missing_origin_returns_notification_data_type_code_1",
        "test_capability_route_refresh_in_open",
        "test_cease_subcodes_all_defined",
        "test_capability_tlv_roundtrip",
        "test_unsupported_capability_notification",
        "test_fsm_error_subcodes_all_defined",
        "test_capability_four_byte_asn_in_open",
        "test_open_my_as_uses_as_trans_for_4byte_asn",
        "test_route_refresh_subtype_*",
        "test_capability_extended_message_parsed",
        "test_attr_*",
        "test_on_established_ipv6_capable_peer_receives_both_eors",
        "well_known_communities",
    },
    "crates/ironbgp-rib/RFC.md": {
        # History: the test that asserted the corrected behaviour.
        "stale_loses_to_non_stale_before_all_other_criteria",
    },
    "crates/ironbgp-rpki/RFC.md": {
        # History: the tests that were replaced or renamed by the fix.
        "cache_reset_mid_stream_triggers_full_resync_on_same_connection",
        "empty_as_path_never_matches_and_never_panics",
    },
    "crates/ironbgp-session/RFC.md": {
        # Outside this repository: BIRD, and the Linux kernel.
        "bgp_decode_attrs",
        "inet_csk_listen_stop",
        "inet_csk_reqsk_queue_add",
        "tcp_v4_syn_recv_sock",
    },
    "crates/ironbgpd/RFC.md": {
        # Outside this repository: the Linux kernel.
        "fib_table_delete",
    },
}


def cited_names(span: str):
    """The test-like names one backticked span cites."""
    span = span.strip()
    group = re.fullmatch(r"(?:[\w:]*::)?\{([^}]*)\}", span)
    parts = [p.strip() for p in group.group(1).split(",")] if group else [span]
    for part in parts:
        name = part.split("::")[-1]
        if name.endswith("()"):
            name = name[:-2]
        if name.endswith("*"):
            # A prefix: any function whose name starts with it.
            if re.fullmatch(r"[a-z][a-z0-9]*_[a-z0-9_]*", name[:-1]):
                yield name
        elif TEST_NAME.fullmatch(name):
            yield name


def citation_checks() -> list:
    fns, other = set(), set()
    for directory, subdirs, files in os.walk(ROOT):
        subdirs[:] = [d for d in subdirs if d != "target" and not d.startswith(".")]
        for file in files:
            path = Path(directory) / file
            if file.endswith(".rs"):
                text = path.read_text(encoding="utf-8", errors="replace")
                fns.update(RUST_FN.findall(text))
                other.add(path.stem)
                for pattern in RUST_OTHER:
                    other.update(pattern.findall(text))
            elif file.endswith(".proto"):
                other.update(PROTO_FIELD.findall(path.read_text(encoding="utf-8")))

    def defined(name: str) -> bool:
        if name.endswith("*"):
            return any(f.startswith(name[:-1]) for f in fns)
        if name in fns:
            return True
        return not name.startswith(("test_", "prop_")) and name in other

    docs = sorted(ROOT.glob("crates/*/RFC.md")) + [
        ROOT / "RFC_REQUIREMENTS.md",
        ROOT / "RFC_AUDIT.md",
    ]
    errors = []
    for doc in docs:
        rel = doc.relative_to(ROOT).as_posix()
        allowed = CITATION_ALLOWLIST.get(rel, set())
        placeholders = CITATION_ALLOWLIST["*"]
        used = set()
        for number, line in enumerate(doc.read_text(encoding="utf-8").splitlines(), 1):
            for span in INLINE_CODE.findall(line):
                for name in cited_names(span):
                    if defined(name) or name in placeholders:
                        continue
                    if name in allowed:
                        used.add(name)
                        continue
                    errors.append(
                        f"{rel}:{number}: cites `{name}`, which no function "
                        "(or, for a name not starting test_/prop_, no other "
                        "item) in the workspace defines"
                    )
        if rel == "RFC_AUDIT.md":
            continue
        for name in sorted(allowed - used):
            errors.append(f"{rel}: allowlisted `{name}` is no longer cited; remove the entry")
    return errors


def include_errors(page: Path, target: str) -> list:
    """An `{{#include path[:anchor or lines]}}` whose file or anchor is missing.

    mdBook only logs a missing include and builds the page without it, so a
    page that quotes a repository file (the containerlab tutorial quotes
    lab/) would silently lose the quote when the file moves.
    """
    path, _, selector = target.partition(":")
    file = (page.parent / path).resolve()
    name = page.relative_to(ROOT)
    if not file.is_file():
        return [f"{name}: includes missing file {path!r}"]
    anchor = selector.split(":")[0]
    if anchor and not anchor.isdigit():
        if f"ANCHOR: {anchor}" not in file.read_text(encoding="utf-8"):
            return [f"{name}: no ANCHOR: {anchor} in {path}"]
    return []


def main() -> int:
    errors = []
    pages = sorted(BOOK.rglob("*.md"))
    if not pages:
        print(f"no pages under {BOOK}", file=sys.stderr)
        return 1
    recipes = {
        m.group(1)
        for line in (ROOT / "Justfile").read_text(encoding="utf-8").splitlines()
        if (m := RECIPE.match(line))
    }
    anchor_cache = {}
    book_text = ""
    # A page included into another is read in that page's place, so its
    # relative links resolve from there.
    included_in = {}
    for page in pages:
        for target in INCLUDE.findall(page.read_text(encoding="utf-8")):
            included_in[(page.parent / target).resolve()] = page

    for page in pages:
        text = page.read_text(encoding="utf-8")
        book_text += text + "\n"
        name = page.relative_to(ROOT)
        # mdBook 0.5 renders a chapter's README.md as index.html but rewrites
        # links to it as README.html, which does not exist on the site.
        if page.name == "README.md":
            errors.append(f"{name}: name the page index.md; mdBook breaks links to README.md")
        for match in REPO_LINK.finditer(text):
            path, anchor = match.group(1).rstrip("/"), match.group(2)
            target = ROOT / path
            if not target.exists():
                errors.append(f"{name}: link to missing repository path {path!r}")
                continue
            if anchor and target.suffix == ".md":
                if target not in anchor_cache:
                    anchor_cache[target] = anchors(target)
                if anchor not in anchor_cache[target]:
                    errors.append(f"{name}: no heading #{anchor} in {path}")
        for target in INCLUDE.findall(text):
            errors += include_errors(page, target)
        base = included_in.get(page.resolve(), page)
        for match in BOOK_LINK.finditer(text):
            path, anchor = match.group(1), match.group(2)
            target = (base.parent / path).resolve() if path else page
            if not target.exists():
                errors.append(f"{name}: link to missing page {path!r}")
                continue
            if anchor:
                if target not in anchor_cache:
                    anchor_cache[target] = anchors(target)
                if anchor not in anchor_cache[target]:
                    errors.append(f"{name}: no heading #{anchor} in {path or page.name}")
        for fragment in code_fragments(text):
            for match in JUST_USE.finditer(fragment):
                if match.group(1) not in recipes:
                    errors.append(f"{name}: `just {match.group(1)}` is not a Justfile recipe")

    ci = ROOT / ".github" / "workflows" / "ci.yml"
    for line in ci.read_text(encoding="utf-8").splitlines():
        match = CI_CARGO_RUN.match(line)
        if match and match.group(1).strip() not in book_text:
            errors.append(f"ci.yml runs `{match.group(1).strip()}`, which the book does not quote")

    errors += generated_checks(pages, included_in)
    errors += figure_checks()
    errors += html_checks()
    errors += lab_build_checks()
    errors += citation_checks()

    for error in errors:
        print(error, file=sys.stderr)
    if errors:
        return 1
    print(f"docs ok: {len(pages)} pages, {len(recipes)} recipes")
    return 0


if __name__ == "__main__":
    sys.exit(main())
