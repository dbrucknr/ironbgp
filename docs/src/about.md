# About this book

The book is built with [mdBook](https://rust-lang.github.io/mdBook/) from
`docs/` (`docs/book.toml`, pages in `docs/src/`). It is static HTML; nothing
runs on a server.

## Viewing and building

```sh
cargo install mdbook --version 0.5.4 --locked
cargo install mdbook-linkcheck2 --version 0.13.0 --locked   # optional locally
mdbook serve docs --open      # live preview at http://localhost:3000 (just docs-serve)
mdbook build docs             # docs/book/ (just docs-build)
./scripts/check-docs.py       # repository links, Justfile recipes, CI commands
```

With `mdbook-linkcheck2` installed, the HTML goes to `docs/book/html/` and the
build fails on a broken link between pages; without it, `docs/book/` holds the
HTML and links are not checked. CI's Book job installs both at the versions
above and runs both checks.

## What belongs here

- **New pages only for what has no other home:** the command reference, the
  maintainer workflow, the crate map and the index of where things live.
- **Everything else is linked, not copied.** Configuration, architecture,
  decisions, readiness, RFC status, test strategy and results stay in the
  repository's own Markdown files and are linked on GitHub. A copy would drift.
- **Commands are quoted from their source** (the `Justfile`, `ci.yml`, a
  binary's `--help`), and checked by running them or their `--help` before
  they are added. When a recipe or CI step changes, change this book in the
  same pull request.

## Checks

| Check | Catches |
|---|---|
| `mdbook build docs` with `mdbook-linkcheck2` | A link to a book page or heading that does not exist |
| `scripts/check-docs.py` | A link to `github.com/dbrucknr/pathvector/blob/main/<path>` or `tree/main/<path>` whose file is not in the repository, or whose `#anchor` is not a heading of that Markdown file; a `just <recipe>` the `Justfile` does not define; and a single-line `cargo` command in `ci.yml` that the book does not quote verbatim |

## Publishing

The repository includes `.github/workflows/docs-pages.yml`, which builds the
book and deploys it to GitHub Pages. It runs only when started by hand, and
only does something once Pages is enabled for the repository with GitHub
Actions as its source.
