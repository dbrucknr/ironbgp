## 2026-12-06 (repository: shipped crates move to `crates/`, tooling to `tools/`)

The eleven crates the released binaries are built from (`ironbgp`, `ironbgpd`,
`ironbgp-bmp`, `ironbgp-client`, `ironbgp-credentials`, `ironbgp-policy`,
`ironbgp-rib`, `ironbgp-rpki`, `ironbgp-session`, `ironbgp-sys`,
`ironbgp-types`) now live under `crates/`, and the six test and development tools
(`ironbgp-e2e`, `ironbgp-fuzz`, `ironbgp-lab`, `ironbgp-loadtest`,
`ironbgp-mrt`, `ironbgp-stress`) under `tools/` (DECISIONS.md ADR-060). No code
behavior changed and no crate was renamed: `cargo -p <crate>` and `use` paths work as
before. The workspace members are the globs `crates/*` and `tools/*`, with
`tools/ironbgp-fuzz` still its own workspace. `codecov.yml`'s product and tooling
lists are now `crates/**` and `tools/**`, and `scripts/check-codecov-paths.py` fails
CI for a crate outside both directories. The Justfile, CI workflows, Dockerfiles,
docker-compose file, docs scripts, handbook and living documents use the new paths.
Links to the old paths on GitHub no longer resolve.
