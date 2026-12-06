## 2026-12-06 (repository: shipped crates move to `crates/`, tooling to `tools/`)

The eleven crates the released binaries are built from (`pathvector`, `pathvectord`,
`pathvector-bmp`, `pathvector-client`, `pathvector-credentials`, `pathvector-policy`,
`pathvector-rib`, `pathvector-rpki`, `pathvector-session`, `pathvector-sys`,
`pathvector-types`) now live under `crates/`, and the six test and development tools
(`pathvector-e2e`, `pathvector-fuzz`, `pathvector-lab`, `pathvector-loadtest`,
`pathvector-mrt`, `pathvector-stress`) under `tools/` (DECISIONS.md ADR-060). No code
behavior changed and no crate was renamed: `cargo -p <crate>` and `use` paths work as
before. The workspace members are the globs `crates/*` and `tools/*`, with
`tools/pathvector-fuzz` still its own workspace. `codecov.yml`'s product and tooling
lists are now `crates/**` and `tools/**`, and `scripts/check-codecov-paths.py` fails
CI for a crate outside both directories. The Justfile, CI workflows, Dockerfiles,
docker-compose file, docs scripts, handbook and living documents use the new paths.
Links to the old paths on GitHub no longer resolve.
