# Lint, format and rustdoc

The workspace enables `clippy::all` and `clippy::pedantic` as errors. CI's Lint,
Docs and e2e jobs pin the toolchain (currently 1.99.0 in
`.github/workflows/ci.yml`) so that a new stable release cannot fail every open
pull request; a local stable newer than that can report lints CI does not.

## The two clippy commands CI runs

| Command | Where CI runs it |
|---|---|
| `cargo clippy --workspace --exclude pathvector-e2e --all-targets -- -D warnings -A clippy::similar_names` | Lint job. Same as `just lint` |
| `cargo clippy -p pathvector-e2e --all-targets -- -D warnings` | e2e job, after the images are built. Also the first step of `just e2e` |

`pathvector-e2e` is linted separately because it pulls in `testcontainers`, a
heavy dependency the other jobs do not need.

## Linux-only code on macOS

| Command | What it does / when |
|---|---|
| `just lint-linux` | The Lint job's clippy inside a `rust:1.88-slim` `linux/amd64` container. Run it whenever you touch `#[cfg(target_os = "linux")]` code on a Mac: that code is never compiled there, so its lints only show up in CI |

The first run is slow (image pull and a cold build); each checkout or worktree
gets its own target volume. Details and the lints that usually bite:
[CONTRIBUTING.md, The macOS / Linux clippy split](https://github.com/dbrucknr/pathvector/blob/main/CONTRIBUTING.md#the-macos--linux-clippy-split).

```sh
docker volume ls --filter name=pathvector-linux-target-   # one per checkout; remove stale ones
```

## Format

| Command | What it does / when |
|---|---|
| `cargo fmt --check` | As CI runs it (`just fmt-check`); changes nothing |
| `cargo fmt` | Rewrites the files |

## Rustdoc

| Command | What it does / when |
|---|---|
| `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` | CI's Docs job (`just doc`): any rustdoc warning, such as a broken intra-doc link, fails |

## Lockfile of the fuzz crate

`pathvector-fuzz` is outside the workspace, so no other pull-request job reads
its lockfile. The Lint job fails when it no longer matches the manifests
(dependency resolution only, no compilation):

```sh
cargo metadata --locked --format-version 1 --manifest-path tools/pathvector-fuzz/Cargo.toml > /dev/null
```

If it fails, run the same command without `--locked`, or `cargo update
--manifest-path tools/pathvector-fuzz/Cargo.toml -p <crate>` for a targeted change,
and commit `tools/pathvector-fuzz/Cargo.lock`.

## This book

| Command | What it does / when |
|---|---|
| `./scripts/gen-docs.py` | Renders the generated pages into `docs/src/gen/`; needed before any `mdbook` command |
| `mdbook build docs` | Builds the book into `docs/book/`; with `mdbook-linkcheck2` installed, also fails on a broken link between pages |
| `./scripts/check-docs.py` | Fails on a broken repository link or anchor, an unknown `just` recipe, an unquoted CI command, or an incomplete rendered page ([About this book](../about.md#checks)) |
| `just docs-build` | All three, in that order, as CI does |
| `just docs-serve` | `gen-docs`, then a live-reloading preview at `http://localhost:3000` |
