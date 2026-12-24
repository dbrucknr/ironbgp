# Releasing ironbgp

## The short version

```bash
# Make sure main is clean and CI is green first, then:
git tag v0.1.0
git push origin v0.1.0
```

That's it. GitHub Actions handles everything else automatically.

---

## What happens when you push a tag

Pushing a `v*.*.*` tag triggers three jobs in `.github/workflows/publish.yml`:

**`publish` job** (also runs on every main push)
- Builds the `ironbgpd` Docker image and pushes it to `ghcr.io/dbrucknr/ironbgp` with no tag
- Makes its SBOM and scans it. On a tag, a High or Critical vulnerability that has a fix stops the release here; on main it is a warning
- Attests its provenance and SBOM
- Tags it `:0.1.0`, `:0.1`, `:latest` (not for a pre-release) and `:sha-<short>`; from main, `:main` and `:sha-<short>`

**`build` jobs** (tag pushes only)
- Builds static binaries in parallel across 4 targets (~15–20 min total):

  | Archive | What it is |
  |---|---|
  | `ironbgpd-v0.1.0-x86_64-unknown-linux-musl.tar.gz` | Daemon, Linux x86_64, fully static |
  | `ironbgpd-v0.1.0-aarch64-unknown-linux-musl.tar.gz` | Daemon, Linux arm64, fully static |
  | `ironbgp-v0.1.0-x86_64-unknown-linux-musl.tar.gz` | CLI, Linux x86_64, fully static |
  | `ironbgp-v0.1.0-aarch64-unknown-linux-musl.tar.gz` | CLI, Linux arm64, fully static |
  | `ironbgp-v0.1.0-aarch64-apple-darwin.tar.gz` | CLI, macOS Apple Silicon |
  | `ironbgp-v0.1.0-x86_64-apple-darwin.tar.gz` | CLI, macOS Intel |

**`release` job** (tag pushes only, when the image and all four builds succeeded)
- Makes an SBOM for each archive (`<archive name>.spdx.json`) and scans each, with the same rule as the image
- Writes `SHA256SUMS`, and attests the provenance of all 13 files
- Creates a GitHub Release at `github.com/dbrucknr/ironbgp/releases/tag/v0.1.0` with the 13 files
- Auto-generates release notes from merged PRs since the last tag
- Marks it a pre-release if the version has a hyphen (`v0.2.0-rc1`): it is then neither the "latest" release nor `:latest`

---

## Step-by-step checklist

1. **Verify CI is green on main** — check `github.com/dbrucknr/ironbgp/actions` before tagging. The release workflow does not wait for CI; a broken tag is harder to undo than a skipped one.

2. **Collect the changelog fragments** — run `./scripts/collect-changelog.sh`, which moves the entries in `changelog.d/` into `CHANGELOG.md`. Add a section for the new version if it needs one, keeping the existing format (date + bullet items), and merge the result before tagging.

3. **Choose a version number** — ironbgp follows [SemVer](https://semver.org/):
   - `PATCH` (`v0.1.1`) — bug fixes, no API changes
   - `MINOR` (`v0.2.0`) — new features, backwards-compatible
   - `MAJOR` (`v1.0.0`) — breaking changes (not yet; project is pre-1.0)

   Set it in `crates/ironbgpd/Cargo.toml` and `crates/ironbgp/Cargo.toml` too: it is what `ironbgpd --version` prints, and what tells an operator which binary is which.

   Then protect what this release adds to the management API, and commit the changed file with it ([why](crates/ironbgpd/PERSISTENCE.md#changing-the-management-api)):
   ```bash
   UPDATE_API_SNAPSHOT=1 cargo test -p ironbgpd --bin ironbgpd the_api_still_has
   ```

4. **Create and push the tag from main:**
   ```bash
   git checkout main
   git pull
   git tag v0.1.0
   git push origin v0.1.0
   ```

5. **Watch the Actions run** — go to the Actions tab and open the "Publish" workflow triggered by the tag. `publish`, `release` and 4 parallel `build` jobs, one per target, should appear.

6. **Verify the release page** — once the jobs finish, go to `github.com/dbrucknr/ironbgp/releases`. The new release should have 6 `.tar.gz` archives, 6 `.spdx.json` SBOMs and `SHA256SUMS` attached, and auto-generated release notes listing the PRs included since the last tag. Then run the commands in [Verifying what you downloaded](docs/src/deploy/index.md#verifying-what-you-downloaded) on it.

---

## If something goes wrong

**A job failed** — nothing is on the releases page, because the release is created last. The image may already be tagged. Fix the underlying issue, then delete the tag and re-push:
```bash
git tag -d v0.1.0                  # delete local tag
git push origin :refs/tags/v0.1.0  # delete remote tag
# fix the issue, then re-tag
git tag v0.1.0
git push origin v0.1.0
```

**The vulnerability gate failed** — the log names each finding and the version that fixes it. For a crate, run `cargo update -p <crate>`. For a Debian package, run the job again: the image installs Debian's current packages each time. If the finding does not apply, add it under `ignore:` in a `.grype.yaml` at the root with the reason ([format](https://github.com/anchore/grype#specifying-matches-to-ignore)).

**You tagged the wrong commit** — if the release was published, delete it first (`gh release delete v0.1.0`): the workflow does not replace one. Then as above: delete both the local and remote tag, and re-tag the correct commit.

**The `aarch64-unknown-linux-musl` build failed inside cross** — this target builds inside a Docker container. If protoc installation fails, check `Cross.toml` at the workspace root. The `pre-build` hook must install protoc and cargo-auditable before cargo runs; a `sha256sum` failure there means a download is not the one pinned.

---

## Installing a released binary (reference)

[Verifying what you downloaded](docs/src/deploy/index.md#verifying-what-you-downloaded) has the commands to download and check an archive. Then:

```bash
tar xzf ironbgpd-v0.2.0-x86_64-unknown-linux-musl.tar.gz
sudo install -m 0755 ironbgpd /usr/local/bin/
ironbgpd --version
```
