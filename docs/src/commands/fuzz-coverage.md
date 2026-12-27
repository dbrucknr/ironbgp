# Fuzzing, coverage and mutation checks

## Fuzzing

`cargo fuzz` needs a nightly toolchain (`rustup toolchain install nightly`) and
`cargo install cargo-fuzz --locked`. The fuzz crate is `tools/ironbgp-fuzz/`, a
separate workspace; its targets are `session_framing`, `session_message`,
`update_rfc7606`, `open_negotiation`, `rtr_pdu`, `bmp_stream`,
`client_convert`, `prefix_text` and `fib_journal` (what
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

Mutation evidence comes in two kinds, as
[ENGINEERING_PRINCIPLES.md](https://github.com/dbrucknr/ironbgp/blob/main/ENGINEERING_PRINCIPLES.md#validate-the-tests-and-their-oracles)
asks: break the code on purpose and show that a test fails.

### cargo-mutants

[cargo-mutants](https://mutants.rs/) makes every simple mutation it can (a
flipped comparison, a swapped operator, a function that returns a default),
runs the tests against each, and reports the mutants no test caught. Install
it once with `cargo install cargo-mutants --version 27.1.0 --locked`; it also
needs `cargo-nextest`. Nothing in any `Cargo.toml` depends on it.

Every pull request that changes Rust code gets a run on the lines it changed
(`.github/workflows/mutants.yml`, four "Mutants (advisory)" jobs). **A missed
mutant does not fail the job**: it is a warning on the line and an entry in the
job's summary, to be triaged as below. The job fails only when it could not
test, for example because the tests fail without any mutant. Each of the four
stops after 75 minutes and then says how many mutants it did not reach; run
those locally. It uses the tests of the crate a mutant is in, so one that only
another crate's tests catch is reported as missed.

The configuration is `.cargo/mutants.toml`. It:

- runs the tests with nextest, which does not run doctests: a mutant only a
  doctest catches is reported as missed;
- excludes files that no test build compiles: the Kani-only
  `crates/ironbgp-types/src/kani_proofs.rs` and
  `crates/ironbgp-session/src/message/update_proofs.rs` (their harnesses have
  their own `kani::cover!` checks), and `crates/ironbgp-session/src/lab_mutant.rs`
  (only the `lab-mutants` feature compiles it); and the harness and tool crates
  `ironbgp-e2e`, `ironbgp-stress`, `ironbgp-mrt`, `ironbgp-loadtest` and
  `ironbgp-fuzz`;
- excludes, by `exclude_re`, each single mutant that no test can or should
  catch: an equivalent one (it changes no result a caller can see), a harmless
  one (message text, a detail count, a tuning size), or one inside a `#[cfg]`
  block no test build compiles. Every entry has a comment saying why.

| Command | What it does / when |
|---|---|
| `cargo mutants -p ironbgp-types` | Every mutant in one crate, against that crate's tests. `ironbgp-types` takes a few minutes; a large crate takes hours, so run it in a quiet window |
| `git diff origin/main > /tmp/pr.diff && cargo mutants --in-diff /tmp/pr.diff` | Only the mutants in lines a branch changed. The quick check for a pull request |
| `cargo mutants -p ironbgp-types --list` | List the mutants without running them |
| `cargo mutants -p ironbgp-types -F 'AsPath::is_empty'` | Only the mutants whose names match a regex |
| `cargo mutants -p ironbgp-types --test-package ironbgp,ironbgp-rib,… --timeout 1800` | Run the tests of other crates too, to see whether a survivor is caught elsewhere |

For the last form, name the packages rather than use `--test-workspace=true`:
that would run `ironbgp-e2e`, which needs Docker and the lab lock. Set
`--timeout` as well, because the baseline that sets the timeout runs only the
mutated crate's tests. Add `-j 2` (or more) to test mutants in parallel; each
job is a full build, so leave cores for other work.

Results go to `mutants.out/` (`-o <dir>` puts it elsewhere). `missed.txt`
lists the survivors, `caught.txt`, `timeout.txt` and `unviable.txt` (the
mutant did not compile) the rest; each mutant's log and diff are under
`log/` and `diff/`. Triage each survivor:

1. **A test gap.** Write a test whose expected value comes from the RFC or the
   design record, not from what the code returns today, and check that it
   kills the mutant. If the test shows the code is wrong, that is a defect:
   open an issue.
2. **A mutant no test can or should catch.** Add it to `exclude_re` in
   `.cargo/mutants.toml`. An entry without a comment giving the reason is not
   accepted in review. The reason must say why no caller can see the change
   (equivalent), or why the change does not matter (text, a detail count, a
   tuning size), or which `#[cfg]` keeps the code out of every test build.
   "Hard to test" is not a reason: write the test, or open an issue.
3. **Caught only by another crate's tests.** Leave it in the list; don't
   exclude it. Run with `--test-package` (above) to confirm.

How to write an `exclude_re` entry. The regex is matched against the
mutant's name as `--list` prints it, `<file>:<line>:<col>: <mutation>`:

- A whole-function replacement (`replace f -> T with …`), a match guard or a
  deleted match arm names its own site: match it without the position
  (`file\.rs:\d+:\d+: replace …`).
- An operator mutation (`replace < with <= in judge`) names only the operator
  and the function, and a function can hold many. Pin it to its line and
  column. When code above it moves, the entry stops matching and the mutant
  shows up as missed again, which is the safe direction: check that the
  reason still holds, then update the position.
- Group mutants in one entry only when they share one reason.
- Check the edit is exact: `cargo mutants --list` for the crate, with and
  without `--no-config`, must differ by exactly the mutants you meant
  (`comm -23` of the two sorted lists). Do this for the whole workspace
  (`--workspace`) too.

### State per crate

Each row is a full run with the configuration, crate tests only, nextest,
`--timeout 300`. "Missed" counts the survivors after the exclusions. A
timeout is a catch: the mutant stops a loop advancing (or stops the test
suite from finishing after tests have already failed), so the test run
never ends.

| Crate (scope) | Run | Excluded | Missed | Timeouts | Unexplained survivors |
|---|---|---|---|---|---|
| `ironbgp-types` | 2026-12-16 | 35 (33 Kani-only, 2 equivalent) | 0 | 0 | none |
| `ironbgp-rib` | 2026-12-17 | 29 equivalent or harmless | 15, all caught by `ironbgpd`'s tests | 4 (3 fail crate tests before hanging; 1 a loop that stops advancing) | none |
| `ironbgp-session` | 2026-12-17 | 111 (74 not compiled by any test build, 37 equivalent or harmless) | 0 | 20 (11 loops a mutant stops advancing; 9 where tests had already failed when the run hit its time limit) | none |
| `ironbgp-lab` (judge verdict files `checks`, `wire`, `recovery`, `model`, `corrected`, `rib`) | 2026-12-17 | 88 equivalent or harmless | 1: `wire.rs` `tcp_view` `>` to `>=`, a stricter rule left as an owner decision, not a wrong verdict | 3 (loops a mutant stops advancing) | none |

The first full run on `ironbgp-types` left 51 survivors: 33 in
`kani_proofs.rs`, 2 equivalent, and 16 with no test in the crate, which now
have tests. The runs on `ironbgp-rib`, `ironbgp-session` and the judge
added tests for every survivor that was a gap in what the code decides
([#617](https://github.com/dbrucknr/ironbgp/issues/617) has the counts). The
verification run of `ironbgp-session` found one more: AS 0 twice in one
`AS_PATH` segment cancelled out under an `|` to `^` mutation, which the
property test reached only by chance. It now has tests (RFC 7607 §2).

### Hand-made controls

cargo-mutants mutates one expression at a time, so it cannot test a verdict
about a whole scenario: that a judge fails a run that broke the rule it
checks. Those checks keep hand-made controls: break the code or the scenario
on purpose, show the check fails, and say so in the pull request or changelog
fragment ("two mutants fail it: …"). Several harnesses have a built-in
negative control for the same purpose (the two `capacity` flags are hidden
from `--help`):

| Negative control | Must fail |
|---|---|
| `capacity --expect-extra 1` | Every run, at the deadline |
| `capacity --change-ghost` | Every run of `change-during-dump` |
| `soak --fail-fast` against a deliberately broken daemon | At the first failed check |
| An e2e test run against an older image via `IRONBGP_E2E_DAEMON_IMAGE` | Where its changelog says it fails on the old code ([e2e](e2e.md)) |
