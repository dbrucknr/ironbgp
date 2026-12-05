#!/usr/bin/env python3
"""Checks the handbook in docs/src against the repository it describes.

mdBook's link checker (mdbook-linkcheck2) covers links between book pages
but not their #anchors. This covers that, and what the checker cannot see
because the book links to repository files on GitHub instead of copying them:

1. Every link to https://github.com/dbrucknr/pathvector/{blob,tree}/main/<path>
   names a path that exists in this checkout, and an #anchor on a Markdown
   file names one of its headings (GitHub's heading slugs). An #anchor on a
   link between book pages names a heading of that page (mdBook's ids are
   formed the same way for the headings used here).
2. Every `just <recipe>` quoted in code names a recipe the Justfile defines.
3. Every single-line `run:` command in .github/workflows/ci.yml that invokes
   cargo appears verbatim in the book, so a change to CI's commands has to
   update the command reference too.

Run from anywhere: ./scripts/check-docs.py. Exits 1 on any failure.
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BOOK = ROOT / "docs" / "src"
REPO_LINK = re.compile(
    r"https://github\.com/dbrucknr/pathvector/(?:blob|tree)/main/([^\s)#>\"']*)(?:#([^\s)>\"']*))?"
)
# A link between book pages: `](page.md)`, `](page.md#anchor)` or `](#anchor)`.
BOOK_LINK = re.compile(r"\]\((?![a-z]+:)([^)\s#]*\.md)?(?:#([^)\s]+))?\)")
FENCE = re.compile(r"^\s*(```|~~~)")
INLINE_CODE = re.compile(r"`([^`]+)`")
JUST_USE = re.compile(r"(?:^|[\s(|;&])just ([a-z][a-z0-9_-]*)")
RECIPE = re.compile(r"^([A-Za-z_][\w-]*)\b[^:\n]*:(?!=)")
CI_CARGO_RUN = re.compile(r"^\s*(?:- )?run: (.*\bcargo .*)$")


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

    for page in pages:
        text = page.read_text(encoding="utf-8")
        book_text += text + "\n"
        name = page.relative_to(ROOT)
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
        for match in BOOK_LINK.finditer(text):
            path, anchor = match.group(1), match.group(2)
            target = (page.parent / path).resolve() if path else page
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

    for error in errors:
        print(error, file=sys.stderr)
    if errors:
        return 1
    print(f"docs ok: {len(pages)} pages, {len(recipes)} recipes")
    return 0


if __name__ == "__main__":
    sys.exit(main())
