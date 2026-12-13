## 2026-12-13 (ironbgpd, CI: the tests build on macOS again, and CI checks that they do — issue #519)

`lock_timing::trace` called `getrusage(UsageWho::RUSAGE_THREAD)`. `nix` provides
that only on Linux, and the call had no `cfg` gate, so `cargo test -p ironbgpd`
did not compile on macOS. CI runs only on Linux and never noticed. The
per-thread counters are now read on Linux only. Elsewhere they stay zero, as
`blocked` is `None` there. Linux behaviour is unchanged. Test helpers that only
Linux-gated tests use (`ironbgp-session`'s `ttl_tests`, `ttl::tests::v4`,
`ironbgp-sys`'s `min_ttl::tests::v6`) were dead code on macOS and are now
gated or allowed, so the macOS test build is free of warnings.

A new CI job, "macOS type-check", runs `scripts/check-macos-tests.sh`
(`just check-macos`). It type-checks every crate's tests for
`aarch64-apple-darwin` from Linux with `-D warnings`. A stub C compiler and a
`links` override for jemalloc stand in for the C dependencies, and nothing is
linked. Removing any of the gates fails it.
