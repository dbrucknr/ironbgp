# Lint, format and rustdoc

The workspace enables `clippy::all` and `clippy::pedantic` as errors. CI's Lint,
Docs and e2e jobs pin the toolchain (currently 1.99.0 in
`.github/workflows/ci.yml`) so that a new stable release cannot fail every open
pull request; a local stable newer than that can report lints CI does not.

## The two clippy commands CI runs

| Command | Where CI runs it |
|---|---|
| `cargo clippy --workspace --exclude ironbgp-e2e --all-targets -- -D warnings -A clippy::similar_names` | Lint job. Same as `just lint` |
| `cargo clippy -p ironbgp-e2e --all-targets -- -D warnings` | e2e job, after the images are built. Also the first step of `just e2e` |

`ironbgp-e2e` is linted separately because it pulls in `testcontainers`, a
heavy dependency the other jobs do not need.

## Linux-only code on macOS

| Command | What it does / when |
|---|---|
| `just lint-linux` | The Lint job's clippy inside a `rust:1.88-slim` `linux/amd64` container. Run it whenever you touch `#[cfg(target_os = "linux")]` code on a Mac: that code is never compiled there, so its lints only show up in CI |

The first run is slow (image pull and a cold build); each checkout or worktree
gets its own target volume. Details and the lints that usually bite:
[CONTRIBUTING.md, The macOS / Linux clippy split](https://github.com/dbrucknr/ironbgp/blob/main/CONTRIBUTING.md#the-macos--linux-clippy-split).

```sh
docker volume ls --filter name=ironbgp-linux-target-   # one per checkout; remove stale ones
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

`ironbgp-fuzz` is outside the workspace, so no other pull-request job reads
its lockfile. The Lint job fails when it no longer matches the manifests
(dependency resolution only, no compilation):

```sh
cargo metadata --locked --format-version 1 --manifest-path tools/ironbgp-fuzz/Cargo.toml > /dev/null
```

If it fails, run the same command without `--locked`, or `cargo update
--manifest-path tools/ironbgp-fuzz/Cargo.toml -p <crate>` for a targeted change,
and commit `tools/ironbgp-fuzz/Cargo.lock`.

## Supply chain and API compatibility

Two jobs check what the code depends on and what it promises, rather than
the code itself ([ADR-085](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-085--dependencies-are-checked-by-cargo-deny-and-published-apis-by-cargo-semver-checks-on-every-pull-request)).
CI installs pinned prebuilt binaries of both tools.

| Command | What it does / when |
|---|---|
| `cargo deny --locked check` | Supply chain job (`just deny`): RustSec advisories, licences, sources and duplicate versions, by the policy in `deny.toml` |
| `cargo deny --locked --manifest-path tools/ironbgp-fuzz/Cargo.toml check` | The same for the fuzz crate's own lockfile |
| `cargo semver-checks -p ironbgp-client -p ironbgp-credentials` | Semver job (`just semver`): the crates published on crates.io against their latest published versions |

**When cargo-deny fails on an advisory**, update the crate (`cargo update -p
<crate>`, and the fuzz lockfile with `--manifest-path
tools/ironbgp-fuzz/Cargo.toml`). If no fixed release exists, or the advisory
cannot apply, add it to `ignore` in `deny.toml` with a reason and a condition
for removing it. A licence not in the allow-list is an owner decision, not a
fix.

**When cargo-semver-checks fails**, the change breaks the published API. Either
keep the old item (deprecate it, as `Prefix::address` was), or make the break
deliberate: bump the crate's version to the next breaking one (0.2 → 0.3) in
its `Cargo.toml` and in `[workspace.dependencies]`, and describe the break in
the crate's `CHANGELOG.md`. Before 1.0, a change in the minor version is a
breaking one. `cargo semver-checks` does not see changed behaviour, nor every
changed type; the crate's `RELEASING.md` lists what to compare by hand.

## This book

| Command | What it does / when |
|---|---|
| `./scripts/gen-docs.py` | Renders the generated pages into `docs/src/gen/`; needed before any `mdbook` command |
| `mdbook build docs` | Builds the book into `docs/book/`; with `mdbook-linkcheck2` installed, also fails on a broken link between pages |
| `./scripts/check-docs.py` | Fails on a broken repository link or anchor, an unknown `just` recipe, an unquoted CI command, or an incomplete rendered page ([About this book](../about.md#checks)) |
| `just docs-build` | All three, in that order, as CI does |
| `just docs-serve` | `gen-docs`, then a live-reloading preview at `http://localhost:3000` |
