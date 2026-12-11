# Fuzzing, coverage and mutation checks

## Fuzzing

`cargo fuzz` needs a nightly toolchain (`rustup toolchain install nightly`) and
`cargo install cargo-fuzz --locked`. The fuzz crate is `tools/ironbgp-fuzz/`, a
separate workspace; its targets are `session_framing`, `session_message`,
`update_rfc7606`, `open_negotiation`, `rtr_pdu`, `bmp_stream`,
`client_convert`, `prefix_text`, `originated_store` and `fib_journal` (what
each checks: [TESTING.md, Targets](https://github.com/dbrucknr/ironbgp/blob/main/TESTING.md#targets)). The `Justfile` puts the nightly
`cargo` first on `PATH`, which is the only way to make `cargo-fuzz` use it on a
Homebrew install ([TESTING.md, Fuzz testing](https://github.com/dbrucknr/ironbgp/blob/main/TESTING.md#fuzz-testing)).

| Command | What it does / when |
|---|---|
| `just fuzz-build` | Compile every target, no fuzzing. A quick check after changing a decode path |
| `just fuzz-smoke` | Every target for 60 s each. What CI's Fuzz job runs (on `main` and manual runs, not on pull requests) |
| `just fuzz-framing` | `session_framing` until Ctrl-C, growing `tools/ironbgp-fuzz/corpus/session_framing` |
| `just fuzz-message` | `session_message` until Ctrl-C |
| `just fuzz-rtr-pdu` | `rtr_pdu` until Ctrl-C |
| `cargo fuzz list --fuzz-dir tools/ironbgp-fuzz` | List the targets |
| `cargo metadata --locked --format-version 1 --manifest-path tools/ironbgp-fuzz/Cargo.toml > /dev/null` | The Lint job's check that the fuzz lockfile is current |

`bmp_stream`, `client_convert` and the five newer targets have no
long-running recipe; run them the way `fuzz-smoke` does, without `-max_total_time`. A crash input lands under
`tools/ironbgp-fuzz/artifacts/<target>/`; CI uploads that directory as the
`fuzz-crashes` artifact when the job fails. To reproduce one, give the file to
`cargo fuzz run` with the nightly `cargo` first on `PATH` (the `fuzz-*`
recipes cannot take a file: they `mkdir -p` their argument):

```sh
PATH="$(rustup which --toolchain nightly cargo | xargs dirname):$PATH" \
  cargo fuzz run --fuzz-dir tools/ironbgp-fuzz session_framing \
  tools/ironbgp-fuzz/artifacts/session_framing/crash-<hash>
```

## Model checking (Kani)

[Kani](https://model-checking.github.io/kani/) proves a property for every
input in a harness's bounds, where a fuzz target or a proptest property tries
a sample. The harnesses are behind `#[cfg(kani)]`, so no other build sees
them: `crates/ironbgp-types/src/kani_proofs.rs` (prefix length, masking,
containment, overlap) and `crates/ironbgp-session/src/message/update_proofs.rs`
(IPv4 NLRI decode and encode, AS numbers at both widths, the attribute header).
Why these, and their bounds: [ADR-086](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-086--small-wire-encodings-and-prefix-arithmetic-are-proved-with-kani).

| Command | What it does / when |
|---|---|
| `cargo install --locked kani-verifier --version 0.68.0` then `cargo kani setup` | Once. Setup downloads Kani's own nightly toolchain and CBMC |
| `just kani` | `cargo kani -p ironbgp-types -p ironbgp-session`: every harness, about 2 minutes. CI's Kani job runs the same |
| `cargo kani -p ironbgp-session --harness ipv4_nlri` | The harnesses whose names contain `ipv4_nlri` |

A failed proof prints the failing assertion and `VERIFICATION:- FAILED`;
`cargo kani -Z concrete-playback --concrete-playback=print --harness <name>` prints the input that
breaks it as a unit test. Each harness has `kani::cover!` checks that show its
interesting cases are reachable, so a proof cannot pass by excluding them.

## Coverage

`cargo install cargo-llvm-cov` once.

| Command | What it does / when |
|---|---|
| `cargo llvm-cov --workspace --exclude ironbgp-e2e --exclude ironbgp-stress --exclude ironbgp-mrt --lcov --output-path lcov.info` | What CI's coverage job runs and uploads to Codecov, on every pull request and push to `main` ([Testing: coverage](../dev/testing.md#coverage)) |
| `cargo llvm-cov --workspace` | Summary table in the terminal |
| `cargo llvm-cov -p ironbgp-policy --show-missing-lines` | Uncovered lines of one crate |

## Mutation checks

The repository has no `cargo-mutants` configuration and no recipe or CI job
for it. Mutation evidence is produced by hand, as
[ENGINEERING_PRINCIPLES.md](https://github.com/dbrucknr/ironbgp/blob/main/ENGINEERING_PRINCIPLES.md#validate-the-tests-and-their-oracles)
asks: break the code on purpose, show the test fails, and say so in the pull
request or changelog fragment ("two mutants fail it: …"). Several harnesses
have a built-in negative control for the same purpose (the two `capacity`
flags are hidden from `--help`):

| Negative control | Must fail |
|---|---|
| `capacity --expect-extra 1` | Every run, at the deadline |
| `capacity --change-ghost` | Every run of `change-during-dump` |
| `soak --fail-fast` against a deliberately broken daemon | At the first failed check |
| An e2e test run against an older image via `IRONBGP_E2E_DAEMON_IMAGE` | Where its changelog says it fails on the old code ([e2e](e2e.md)) |
