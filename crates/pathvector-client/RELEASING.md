# Releasing `pathvector-client`

The client is published to crates.io by hand, separately from the daemon
release in the repository's `RELEASING.md`. Its tags are
`pathvector-client-vX.Y.Z`. They do not match the daemon's `v*.*.*` release
trigger, so pushing one starts no workflow.

`pathvector-client` depends on `pathvector-credentials`. Publish that crate
first whenever its version in the workspace is not on crates.io yet. For 0.2.0
this is the case: `pathvector-credentials` 0.1.0 has never been published.

## 1. Prepare the release pull request

1. **Choose the version.** Before 1.0, any breaking change bumps the minor
   version (0.1 → 0.2); additions and fixes bump the patch version. Run
   `cargo semver-checks` to find breaking changes (step 3).
2. **Bump it in two places**: `version` in `crates/pathvector-client/Cargo.toml`,
   and the `pathvector-client` entry in the root `Cargo.toml`'s
   `[workspace.dependencies]`. Then update both lockfiles:

   ```bash
   cargo check -p pathvector-client
   cargo metadata --format-version 1 --manifest-path tools/pathvector-fuzz/Cargo.toml > /dev/null
   ```

3. **Check semver against the last published version:**

   ```bash
   cargo install cargo-semver-checks --locked   # once
   cargo semver-checks check-release -p pathvector-client \
       --baseline-version 0.1.0 --release-type patch
   ```

   `--release-type patch` makes it report every breaking change; without it, a
   0.x minor bump skips the checks. It does not see changed field types,
   changed return types or changed behavior: compare the public API by hand
   as well.
4. **Write the crate changelog**: a section in
   `crates/pathvector-client/CHANGELOG.md` listing every breaking change, what
   was added, and an "Upgrading from" section. Add a fragment for the
   repository changelog in `changelog.d/` too.
5. **Check the package:**

   ```bash
   cargo package --list -p pathvector-client
   RUSTDOCFLAGS="-D warnings" cargo doc -p pathvector-client --no-deps --all-features
   cargo test -p pathvector-client --all-features      # includes the README doctests
   cargo publish --dry-run -p pathvector-credentials -p pathvector-client
   ```

   The list must include `proto/pathvector/v1/management.proto`, `build.rs`,
   `README.md`, `CHANGELOG.md` and `LICENSE`, and nothing else outside `src/`
   and `tests/`. Naming both packages in the dry run lets Cargo resolve
   `pathvector-credentials` from the workspace before it is on crates.io.
   The proto file in the crate is a copy of the root `proto/` one; they must
   be identical (`diff -r proto crates/pathvector-client/proto`).
   - [ ] **Metadata contains no personal email.** `authors` is a name only,
     and the packaged files hold no address:

     ```bash
     cargo publish --dry-run -p pathvector-credentials -p pathvector-client
     grep -rnE '[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[a-z]{2,}' \
         target/package/pathvector-client-*/ target/package/pathvector-credentials-*/ \
         --exclude-dir=target --exclude=Cargo.lock --exclude=.cargo_vcs_info.json
     ```

     The `grep` must print only addresses that belong in the code: example
     addresses and `noreply` ones.
6. Merge the pull request with CI green.

## 2. Publish

From a clean checkout of the merged commit on `main`:

```bash
git switch main && git pull --ff-only
git status --short                     # must print nothing
cargo publish --dry-run -p pathvector-credentials -p pathvector-client
cargo publish -p pathvector-credentials -p pathvector-client
```

Cargo publishes `pathvector-credentials` first and waits for it to appear in
the index before publishing the client. A version that is already on
crates.io cannot be published again: if `pathvector-credentials` is already
there at the workspace version, publish the client alone with
`cargo publish -p pathvector-client`. The first publish of a crate name needs
an API token allowed to publish new crates.

A published version cannot be replaced, only yanked
(`cargo yank --version X.Y.Z pathvector-client`), so a mistake means a new
patch release.

## 3. Tag

Tag the commit that was published, and push only that tag:

```bash
git tag -a pathvector-client-v0.2.0 -m "pathvector-client 0.2.0"
git push origin pathvector-client-v0.2.0
```

Then check <https://crates.io/crates/pathvector-client> and, once its build
finishes, <https://docs.rs/pathvector-client>. docs.rs builds with all features
(`[package.metadata.docs.rs]`); its build image provides `protoc`.

## Switching a downstream project from a git pin

A project that pinned a commit, for example

```toml
[dependencies]
pathvector-client = { git = "https://github.com/dbrucknr/pathvector", rev = "0123abc" }
```

switches to the release with:

1. Replace the entry with the version:

   ```toml
   [dependencies]
   pathvector-client = "0.2"
   ```

   Do the same for `pathvector-credentials` if the project names it directly,
   and remove any `[patch]` section that points `pathvector-client` at git.
2. Update the lockfile, and confirm the client now comes from crates.io:

   ```bash
   cargo update -p pathvector-client
   cargo tree -i pathvector-client      # shows the version, without a git URL
   grep -A2 'name = "pathvector-client"' Cargo.lock   # source = "registry+…"
   ```

3. Build and run the tests. A test fake that implements `DaemonClient` needs
   every trait method of the release; the crate's `CHANGELOG.md` lists what
   changed since 0.1 and how to upgrade. If the pinned commit was newer than
   the release, compare the two first: features merged after the release are
   not in it.
