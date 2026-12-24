# Testing in ironbgp

- [Which test to write](#which-test-should-i-write), and notes on each kind.
- [**Lessons**](#lessons): the mistakes this project's tests actually made, each as a rule with its
  check. Read the ones that apply before writing or reviewing a test that involves time,
  concurrency, a peer, a port or a negative control.

The commands are in the handbook: [build and test](docs/src/commands/build-test.md),
[end-to-end](docs/src/commands/e2e.md),
[fuzzing, Kani, coverage and mutation checks](docs/src/commands/fuzz-coverage.md). What a change must
bring with it (a regression test, negative controls, failure paths) is in
[AGENTS.md](AGENTS.md#tests-that-come-with-a-change), and the principles are in
[ENGINEERING_PRINCIPLES.md](ENGINEERING_PRINCIPLES.md#validate-the-tests-and-their-oracles).

## Which test should I write?

| You are adding | Write | Where |
|---|---|---|
| A type or function | Unit tests for each edge case and boundary, and a compiled `# Examples` block | `#[cfg(test)] mod tests` in the same file |
| A property that holds for every input | A property test (proptest) | The crate's `src/prop_tests.rs`, or beside the code |
| A decoder, or anything that reads bytes or text from outside | A [fuzz target](#fuzz-testing) with an oracle from the RFC, and unit tests | `tools/ironbgp-fuzz/fuzz_targets/` |
| Arithmetic on a small, closed input space | A [Kani proof](#kani-proofs) | Behind `#[cfg(kani)]` |
| A path whose cost grows with load | A [counted-cost test](#counted-cost-tests): count the work, not the time | Beside the code |
| Routing behaviour across features | An event in the [system model](#the-system-model) | `crates/ironbgpd/src/daemon/system_model_tests.rs` |
| Daemon behaviour at the process boundary | A [test with the real binary](#tests-that-start-the-daemon) | `crates/ironbgpd/tests/` |
| Behaviour toward another BGP implementation, or a gRPC flow | An [end-to-end test](#end-to-end-tests) (Docker) | `tools/ironbgp-e2e/tests/` |
| A CLI command or `DaemonClient` method | A test through [`MockDaemonClient`](#the-cli-and-the-dashboard): one success and one error | `crates/ironbgp/src/` |
| Dashboard output | A [snapshot test](#the-cli-and-the-dashboard) | `crates/ironbgp/src/dashboard.rs` |
| Linux kernel integration | The logic on every platform against a model, the syscalls in a [kernel test](#kernel-tests) | `crates/ironbgp-sys/` |
| Whether a router enforces a block | A lab scenario with negative controls | [`lab/`](lab/README.md) |

Run the workspace with `just test` (`cargo nextest`, then the doc tests). `just ci` adds most of CI's
Rust checks, but not the end-to-end suite, kernel tests, fuzzing or the book.

## The system model

`daemon::system_model_tests` drives the real `DaemonState` through random interleavings of routes,
policy changes, session loss, Graceful Restart, MRAI, BLACKHOLE requests, queue pressure and
restarts, with five mock peers, a recording FIB and a clock that only the test moves. A separate
model, written from the RFCs and ADRs, says what each peer and the FIB must hold, and what a peer may
hold on the way there. The file's header states the model, its sources and what it leaves out.

- `IRONBGP_SYSTEM_MODEL_CASES` sets the number of cases (96 by default);
  `IRONBGP_SYSTEM_MODEL_TRACE=1` prints each event and UPDATE.
- A failure prints the shrunk case and a `cc <seed>` line, and is the same run every time. Locally
  proptest saves the line and tries it first next time. For a failure on CI, put its line in
  `crates/ironbgpd/proptest-regressions/daemon/system_model_tests.txt`.
- `negative_control_*` tests each switch on a mutant, or a fault in the driver, that the model must
  find.
- A known open defect is tolerated behind a named constant, with a strict `#[ignore]` test that fails
  until it is fixed: run the module with `--ignored`.

## Counted-cost tests

A performance regression usually shows up first as more work per route. Counting that work is
deterministic and takes seconds, so it runs in every PR; a timed benchmark needs a quiet machine.
Each test derives its bound from the design or the RFC, writes the derivation next to the bound, and
has a control beside it: a mutant that puts the regression back and must make the check fail
(lessons 2, 5 and 22).

| Counted | Bound | Test |
|---|---|---|
| Store flushes for 2.9M routes in batches of 100,000 | One per write of `WRITE_CHUNK` entries, and a tenth of the batch's holds (ADR-088) | `grpc::batch_tests::a_load_of_2_9m_routes_flushes_far_fewer_times_than_it_holds_the_lock` |
| UPDATEs for a batch of 20,000 routes | The fewest RFC 4271 §4.3 allows for what each pump sends, in at most `ceil(n / HOLD_PREFIXES)` pumps a run (ADR-022, ADR-068) | `daemon::outbound_packing_tests::a_batch_of_later_changes_packs_each_pump_to_the_size_limit` |
| UPDATEs for one change | One; none if nothing changed (RFC 4271 §3.1, §9.2) | `one_change_sends_exactly_one_update` |
| Attribute allocations for 10,000 routes with one set | One in the Loc-RIB, one in each Adj-RIB-Out (ADR-025) | `daemon::origination_interning_tests::a_load_with_one_attribute_set_holds_one_allocation_of_it` |
| MRAI stamp searches and route copies for 100 destinations | One search for each decision that announces or withdraws, no copy (RFC 4271 §9.2.1.1) | `daemon::mrai_gate_cost_tests` |
| eBGP `AS_PATH`s built | One for each run of routes with an equal path toward one AS (RFC 4271 §5.1.2, RFC 5065 §5.3) | `ironbgp-rib`, `outbound::path_memo_tests` |
| Heap blocks for one best-path selection | None up to 8 candidates, then logarithmic (#522) | `ironbgp-rib/tests/selection_allocations.rs` |
| Loc-RIB searches for an insert or withdrawal | One, and one more to remove the last candidate (#522) | `ironbgp_rib::loc_rib::probe_tests` |
| Attribute encodings while grouping | One for each run of routes with the same attributes (#509) | `outbound::grouping_cost_tests` |
| Outbound gauge registrations for a session | Eight at its start, none per pump turn (#509) | `daemon::outbound_gauge_cost_tests` |
| Records of the waiting withdrawals' turns looked at, 20,000 waiting | One for each that stops waiting; one when a turn is first served, none after (ADR-101, review of #674) | `daemon::overlap_tests` |
| Insertions into the index of unsent announcements while an initial walk sends 5,000 routes that do not overlap | Under 500, as the walk's own prefixes are only noted; 5,000 or more with them indexed at their visit (#706, ADR-101) | `daemon::transient_coverage_tests::a_walk_that_nothing_overlaps_leaves_the_index_alone` |
| Records of a pending set looked at, and its storage freed in place, as 50,000 pending prefixes drain | At most 4 per call: one record to add, move or remove, one search of the batch times; none freed in place (review of #286) | `daemon::outbound_queue::tests::a_pending_set_drains_at_the_same_cost_however_many_are_pending` |

## Tests that start the daemon

### Ports in tests that start the daemon

Never bind port 0, drop the listener and hand the number to the daemon: another process can take it
in between. The daemon exits if it can't bind its management port, but treats a BGP or metrics port
as a degradation, so the failure looks like anything but a collision. In order of preference:

1. Hand over a bound socket, or have the code under test bind port 0 and ask it where it listens
   (`bind_bgp_listener(.., 0)`, then `local_addr()`).
2. For the real binary, use `Site::start` in `crates/ironbgpd/tests/common/mod.rs`
   (`start_unattended` if the test doesn't call the daemon). It chooses the management port, and others
   with `choose_bgp_port`, `choose_metrics_port` and `choose_health_port`, and starts again on
   others if one is taken. Read the ports from the `Daemon`, not the `Site`.
3. For the daemon in the test process, `start_free` and `start_free_with` (`supervision_tests.rs`) do
   the same. `start_free_but` does it for a test that holds one of the ports itself, or that expects the
   daemon to lose one.

For a port that must be taken, hold `taken_port()` for the whole test. For one that must refuse
connections, use `ClosedPort`: on Linux it holds the port bound without listening. macOS drops such
connections instead of refusing them, so there it is a released port and not reserved.

A port chosen on one address can be in use on another. To check that the daemon does *not* answer at an
address, hold the port closed there (`hold_closed`, `Site::metrics_closed_at`), or another process can
answer for it.

A retry must be the start the test asked for (lesson 18). `Site::start` puts back the planned-restart
record and the originated-route store; a new state file needs the same.

### A second loopback address

Tests that exchange originated routes put the peer at `127.0.0.2`, because a peer is never sent its
own address as next hop (RFC 4271 §5.1.3). Linux has the address. On macOS add it, and again after
each reboot:

```bash
sudo ifconfig lo0 alias 127.0.0.2 up
```

The peer there dials the daemon (`RoutePeer`): macOS gives a dialled loopback address to both ends.

### Tests that need GoBGP

They are ignored by default, don't run in CI, and need `gobgpd` and `gobgp`:

```bash
cargo test -p ironbgpd --test gr_restart_gobgp -- --ignored
```

## Kernel tests

The logic that mirrors and writes kernel routes is tested on every platform: the route mirror
against a model of the kernel's slot lists (`crates/ironbgp-sys/src/fib/route/tests.rs`), recovery
after lost notifications against a scripted fake kernel (`fib/supervisor/tests.rs`), and the writer
against a model of the kernel operations (`fib::owned::tests`, and `fib::tests` in `ironbgpd`).
Expected results come from the kernel's source and netlink(7), not from the code.

| Live-kernel tests | Run |
|---|---|
| `crates/ironbgp-sys/tests/kernel_fib_netns.rs`: real routes in a throwaway namespace; `kernel_fib_flush_netns.rs`: links going down, in another; `tcp_md5_link_local_netns.rs`: a TCP MD5 key for one link-local address on two links | In CI. [Locally](docs/src/commands/build-test.md#kernel-fib-tests); on macOS, below |
| `crates/ironbgpd/src/fib/kernel_tests.rs`: the asynchronous writer, read back with `ip route` | **By hand only**, below |
| `next_hops_resolve_and_follow_the_kernel_without_a_route_writer` in `crates/ironbgpd/src/daemon/supervision_tests.rs`: the daemon on a real table when the route writer cannot be opened | **By hand only**: the first commands below, with that name in place of `fib::kernel_tests` |
| [`crates/ironbgpd/tests/fib_table_next_hop/run.sh`](crates/ironbgpd/tests/fib_table_next_hop/README.md): the daemon between BIRD peers, for each setting of the two tables | **By hand only**; needs Docker. Its baseline records open gaps: read its README before updating a row |

Tests in one namespace run in parallel: use your own prefixes and interfaces (prefixed
`ironbgptest`), and never add a real default route.

```bash
# The asynchronous writer (Linux, iproute2)
cargo test -p ironbgpd fib::kernel_tests --no-run   # prints the binary path
sudo unshare --net -- sh -c 'ip link set lo up; <binary> fib::kernel_tests --ignored --test-threads=1'

# kernel_fib_netns from macOS
docker run --rm --network none --cap-add NET_ADMIN \
  --sysctl net.ipv6.conf.all.disable_ipv6=0 -v "$PWD":/src -w /src rust:1.88 \
  cargo test -p ironbgp-sys --test kernel_fib_netns -- --ignored
```

## TCP MD5 authentication safety (`ironbgp-sys`)

A bug that accepts a wrong key, or reports a key as installed when it isn't, lets a spoofed session
through. So:

- All `unsafe` code in the workspace is in `ironbgp-sys`; every other crate forbids it. MD5's is in
  `src/tcp/linux.rs`.
- Each layer has its own tests: the key and password types, secrecy (no `Debug` form or error shows a
  password), the errno adapter, the session policy, the sidecar, and the listener, where a key is
  installed before `listen()` and a connection queued before a key change is closed.
- Enforcement is proved on a live kernel over loopback, without privileges:
  `crates/ironbgp-sys/tests/tcp_md5_loopback.rs`,
  `crates/ironbgp-session/tests/listener_md5_loopback.rs` and `daemon::listener_md5_tests`, each over
  `127.0.0.1` and over `::1`. Without
  kernel support they check the `Unsupported` report and skip, but **with `CI` set they fail**, so CI
  can't pass without proving it. The end-to-end MD5 tests (`auth.rs`) run only with `CI` set.

| Platform | `install_tcp_md5_key` | With `required` (the default) |
|---|---|---|
| Linux with `CONFIG_TCP_MD5SIG` | `Ok(())`, no capability needed | Connects; the kernel drops unsigned and wrongly signed SYNs |
| Linux without it (Docker Desktop) | `Unsupported(Kernel { .. })` | Refuses to connect, and closes the peer's connections |
| macOS and others | `Unsupported(Platform)` | The same |

With `best-effort`, the last two connect **unauthenticated**, with a warning.

## Fuzz testing

Property tests try valid inputs; fuzzing tries arbitrary bytes. Where an RFC or the design record
gives a property, the target checks it with an oracle written from the clause: one that only proves
"no panic" would pass a decoder that accepts the wrong thing.

### Targets

Each target's source says what its oracle checks.

| Target | Input |
|---|---|
| `session_framing`, `session_message` | Bytes from a peer: the framing layer, and message bodies past it |
| `update_rfc7606` | An UPDATE body, judged against RFC 7606's error handling at both ASN widths |
| `open_negotiation` | An OPEN in OpenSent: what must be refused, and what must establish, with which values |
| `rtr_pdu`, `bmp_stream` | RTR PDUs from a cache; a BMP stream |
| `client_convert` | Daemon responses, as `ironbgp-client` converts them |
| `prefix_text` | Prefix text in a gRPC request |
| `originated_store`, `fib_journal` | The daemon's state files: damage is never half believed |

The seed corpus in `tools/ironbgp-fuzz/corpus/` gives valid starting points that mutation would hardly
find (the 16-octet marker, a record checksum). What the fuzzer adds isn't committed.
`originated_store` and `fib_journal` compile daemon modules by `#[path]`, since `ironbgpd` is a binary
crate, so the fuzz crate needs `protoc`.

### Nightly and Homebrew

`cargo fuzz` needs nightly. Homebrew's `cargo` ignores `rust-toolchain.toml` and overwrites `CARGO`,
and `cargo-fuzz` always runs whatever `cargo` is first on `PATH`. So only `PATH` works, and the
`Justfile` sets it.

The fuzz crate is a workspace of its own. For rust-analyzer, add `tools/ironbgp-fuzz/Cargo.toml` to
`rust-analyzer.linkedProjects`.

## Kani proofs

A [Kani](https://model-checking.github.io/kani/) proof covers every input within its bounds. Use it
where the input space is small enough to close and one wrong case matters
([ADR-086](DECISIONS.md#adr-086--small-wire-encodings-and-prefix-arithmetic-are-proved-with-kani)).

| Harness | Proves | Bounds |
|---|---|---|
| `nlri_v4_length_masking_and_containment`, `nlri_v6_…` (`ironbgp-types`) | Which lengths are accepted, masking, containment, default and host routes | Every address, length byte and probe address |
| `nlri_v4_overlap` | Overlap, and its symmetry | Every pair of IPv4 prefixes |
| `ipv4_nlri_decodes_and_encodes_as_rfc4271_4_3` (`ironbgp-session`) | What is accepted and consumed, trailing bits cleared, the round trip | Every buffer of up to 6 octets |
| `as_numbers_take_the_session_width_and_as_trans_rfc6793` | The AS at the session's width, or `AS_TRANS` | Every AS, both widths |
| `attribute_header_flags_and_length_rfc4271_4_3` | Flags and length field | Every flags octet and type; lengths 0, 1, 255, 256 |

Write expected values from the RFC or plain integer arithmetic, never by calling the code under test.
Add `kani::cover!` checks that the interesting cases are reachable, and a mutant the proof fails on.
Four such mutants pass all the tests of the crate they are in (one of them: Extended Length used only
above 256 octets), so the proofs add evidence.

## The CLI and the dashboard

The `DaemonClient` trait separates commands from gRPC. Code that calls the daemon takes
`impl DaemonClient`, so `run_with(args, connect)` and `DashboardState::refresh` run against
`MockDaemonClient` (`crates/ironbgp/src/client_trait.rs`), which holds canned responses, can force an
error and records calls. Give new I/O the same kind of seam.

Dashboard panes are rendered into a `ratatui` `TestBackend` and compared with golden files in
`crates/ironbgp/src/snapshots/` ([`insta`](https://crates.io/crates/insta)). Pass changing values in: the
status bar takes the elapsed seconds as an argument. After an intended change, read the `.snap.new`
files, accept them with `cargo insta review`, and commit them with the code. Never accept a snapshot
you haven't read.

## End-to-end tests

`ironbgp-e2e` runs ironbgpd, GoBGP, BIRD, FRR and mock peers as containers, and judges sessions and
routes through the management API and the peers' own tables. It finds what tests inside the workspace
can't: two ends that share a codec bug agree with each other. The files in
`tools/ironbgp-e2e/tests/` are named after what they cover; cite the RFC clause a new test proves.

- Each `Harness::new()` makes a Docker network of its own and removes it on drop. BGP stays between
  containers, so the suite works on macOS too.
- Docker chooses the host ports. Publish a container port with `docker_start`'s `publish` or
  `publish_argument` (`DOCKER_CHOOSES` with testcontainers) and read the host port with
  `management_url` or `published_port`, again after a container restarts: it moves.
- Nothing is retried. A failure is a bug in the daemon, the harness or the test (lesson 1).
- **Rebuild the images after changing daemon code** (`just e2e` does). An old binary in a stale image
  is the usual cause of confusing failures.
- On a shared Docker host, set `IRONBGP_E2E_IMAGE_TAG` (lesson 21).
  [How](docs/src/commands/e2e.md#against-images-of-your-own).
- The FRR image is healthy only once a configured neighbor has left Idle (lesson 26). A configuration
  with no neighbors, or with one shut down, never becomes healthy.
- Peer versions are pinned: GoBGP in the `Justfile` and `ci.yml`, BIRD and FRR as build arguments in
  their Dockerfiles.
- Give every peer its own AS, or the receiver drops re-advertised routes as a loop
  ([CONTRIBUTING.md](CONTRIBUTING.md#end-to-end-tests)).
- GoBGP refuses a BGP Identifier in `127.0.0.0/8` (NOTIFICATION 2/3), and dials its own listener
  unless the neighbor has `passive-mode = true`.

## Coverage

Coverage points at untested code; it isn't evidence on its own
([how it is measured](docs/src/dev/testing.md#coverage)). These stay uncovered:

- the `main` functions of `ironbgpd` and `ironbgp`; the CLI's `run_with` is covered;
- `dashboard::run_dashboard`, which needs a real terminal; its state and rendering are covered;
- Linux-only code in a run on macOS.

## Lessons

Each entry is a mistake this project made and its tests didn't catch at first: the rule, the case it
came from, and what to check. The linked PR holds the details. Add an entry when a fix teaches
something a reviewer would otherwise have to learn again. Keep it short, and **never renumber**:
code comments cite these numbers.

| Your test or review involves | Read |
|---|---|
| A failure seen once, a retry | [1](#1-a-failure-seen-once-is-evidence-not-noise), [18](#18-a-harness-retry-must-leave-no-trace-the-test-can-see) |
| A negative control or a mutant | [2](#2-every-assertion-needs-a-control-that-makes-it-fail), [16](#16-a-negative-controls-margin-must-come-from-the-defect), [22](#22-a-mutant-is-seen-only-on-the-thread-that-activated-it) |
| Time, latency or a deadline | [5](#5-measure-the-quantity-you-mean), [7](#7-wait-on-an-observation-never-on-a-sleep-or-a-yield-count), [13](#13-a-latency-bound-measures-the-scheduler-not-the-design), [14](#14-performance-evidence-names-its-build), [17](#17-when-a-wait-has-two-deadlines-test-that-the-configured-one-decides), [27](#27-a-paused-clock-stops-only-tokios) |
| Concurrency, locks or ordering | [7](#7-wait-on-an-observation-never-on-a-sleep-or-a-yield-count), [15](#15-a-fix-to-an-ordering-invariant-needs-a-model-of-every-path), [19](#19-test-a-bound-with-every-lock-that-stands-in-front-of-it), [25](#25-compare-stamps-only-within-one-locks-order) |
| A size or a bound | [11](#11-a-value-chosen-because-the-tests-pass-is-a-smell), [12](#12-a-test-that-passes-the-bound-must-judge-what-happens-past-it), [17](#17-when-a-wait-has-two-deadlines-test-that-the-configured-one-decides), [19](#19-test-a-bound-with-every-lock-that-stands-in-front-of-it) |
| A peer, or readiness | [4](#4-a-test-peer-must-behave-like-a-real-peer), [26](#26-healthy-has-to-mean-what-the-test-does-next) |
| A port, an address, a file or an image | [6](#6-hold-a-resource-for-as-long-as-the-test-relies-on-it), [21](#21-a-shared-image-tag-can-run-another-branchs-binary), [23](#23-a-polled-file-is-replaced-whole-never-rewritten-in-place), [24](#24-a-documentation-address-can-be-on-this-host) |
| An oracle, or equality | [3](#3-choose-equality-for-the-property-under-test), [9](#9-dont-measure-through-the-channel-you-are-perturbing), [10](#10-keep-one-implementation-of-an-oracle), [12](#12-a-test-that-passes-the-bound-must-judge-what-happens-past-it) |
| Log output | [20](#20-a-thread-local-log-subscriber-sees-only-callsites-its-thread-reached-first) |
| A design trade-off | [8](#8-get-an-independent-review-of-the-premise) |

### 1. A failure seen once is evidence, not noise

**Rule.** Don't re-run CI past a failure nobody has explained. Reproduce it under load
(`just stress-tests '<filter>' <count> load`) or by injecting the suspected delay, then fix the
daemon or the test, whichever was wrong.

**Seen.** Five failures in two days, each once in hundreds or thousands of runs, all had a real cause.
Three were daemon bugs: a route resent because `received_at` was compared (#440), a NOTIFICATION lost
to a RST, and a hold timer that expired with a KEEPALIVE already in the socket (both #446). Two were
test bugs (#444, #447).

**Check.** Does the PR or issue say *why* it failed? "It passed on a re-run" isn't an explanation.

### 2. Every assertion needs a control that makes it fail

**Rule.** For each assertion that decides a verdict, run a deliberately broken variant (a mutant, a
fault, an impossible bound) and show the test fails *on that assertion*. Name the control in the PR.

**Seen.** Five checks looked right and couldn't fail:

- a histogram read twice, which the first read drains, so the longest hold was always 0 (#444);
- "closed after at least N seconds", guaranteed by the test's own sleep (#445);
- a dropped session that passed every check for a withdrawal, since it removes the route too (#442);
- a control counted as caught although its assertion never ran, because the setup had failed (#442);
- a cancellation test that passed without the wait that set up its timing (#445).

**Check.** What would make each assertion fail, and has anyone seen it fail? Is *failed* told apart
from *missing* and *not run*?

### 3. Choose equality for the property under test

**Rule.** Derived `PartialEq` also compares bookkeeping: receipt times, peer identifiers, stale flags.
For "would a peer see a change?", compare what is advertised (`Route::advertises_same`). For RIB and
best-path behaviour keep whole-struct equality, since those fields break ties, and pin the ones that
vary between runs.

**Seen.** The Adj-RIB-Out check compared `received_at` and resent unchanged routes (#440). A RIB test
rightly compared whole routes, but took `received_at` from the clock and failed across a second
boundary (#445).

**Check.** `==` on a whole `Route` or similar: which property is tested? Does each field that varies
either matter to it or have a fixed value?

### 4. A test peer must behave like a real peer

**Rule.** A test peer sends KEEPALIVEs and reads what it is sent, unless the test is *about* one that
doesn't.

**Seen.** Two pacing tests used peers that sent no KEEPALIVE. Under load the dump outlasted the hold
time, and the daemon correctly closed the session (#444, #445).

**Check.** Does the peer have a KEEPALIVE loop, and drain its socket? If not, is that the point?

### 5. Measure the quantity you mean

**Rule.** Wall time under load includes time the scheduler keeps your threads off the CPU. For a claim
about the *work* done under a lock, measure CPU time or count events, not a wall-time tolerance.

**Seen.** A bound on a write's wait in wall time broke on a busy runner: one hold did 2.5 ms of work and
was blocked for 179 ms. The test now asserts CPU time (`lock_timing::trace`) and "at most one hold"
(#444).

**Check.** Does the assertion say what it measures: wall, CPU or a count? Could a slow machine, not slow
code, fail it?

### 6. Hold a resource for as long as the test relies on it

**Rule.** A port, file or address the test depends on stays reserved for the whole test.

**Seen.** A "closed" port came from `free_port()`, which releases it at once. Another daemon's gRPC port
took it, ironbgpd read an HTTP reply as a BGP header, and the test failed (#447). See
[ports](#ports-in-tests-that-start-the-daemon). The e2e harness did the same with the host ports it gave
Docker, and two retries hid it, along with any other intermittent failure (#598).

A closed socket can also stay open for a moment: a child process that another test is starting has a copy
of every descriptor until it calls `exec`. A test bound a released port at once and was refused, and the
daemon bound it a moment later. Only `cargo test` does this, never nextest, which gives each test its own
process: 0 failures in 300 runs alone, about one in four beside tests that start processes (#253).

**Check.** Is a number used after the socket that reserved it is gone? If a failure doesn't come back, was
it run the same way, with the same tests beside it in the process?

### 7. Wait on an observation, never on a sleep or a yield count

**Rule.** To order a step after an event, wait for a signal that it happened: a barrier command, a
recorded transition, a socket event. A sleep or N × `yield_now` proves nothing about order.

**Seen.** Nine sleeps and fixed waits were replaced by observations, each with a control (#445). The e2e
mock peers held a route for 2 s "so that the test can see it"; on a loaded machine the test looked too
late and said it never appeared. They now hold it until the test says it has seen it (#598).

**Check.** `sleep` or `yield_now` in a test: which event is it waiting for, and can the test wait for
that?

### 8. Get an independent review of the premise

**Rule.** When a trade-off rests on a claim about the system, have someone check the claim against the
code first. Give them the code, not your conclusion.

**Seen.** A design accepted a possibly lost Cease to avoid "5 s per stubborn peer at shutdown". Shutdown
already closed every session at once under one deadline, and a lost Cease can leave stale blocks at the
router. The design changed (#344).

**Check.** Does the justification depend on a claim nobody has checked?

### 9. Don't measure through the channel you are perturbing

**Rule.** Ground truth (what was sent, and when) must not cross the path the test breaks. Take it from
the sender's own record, over a path the test doesn't touch.

**Seen.** The lab's exporter inferred when lost probes had been sent from those that arrived. Every
inference failed at an edge: it invented a loss and hid a leak. Carrying the send history inside the
probes failed too, since the block drops those. Both ends now log, and the logs travel another way
(#458).

**Check.** Does any input to the verdict cross what the test breaks? When it goes missing, does the
verdict notice, or infer a value?

### 10. Keep one implementation of an oracle

**Rule.** A judgement (what counts as lost, which window an event is in) lives in one place. Reuse or
feed it. If a second implementation must exist, a differential test compares **every** output of it.

**Seen.** The block verdict was written again in Python: five bugs, all in the copy. The differential
test compared counts and not latencies, so it passed the fifth. The copy is gone (#458).

**Check.** Is this verdict already computed somewhere? If there are two, what keeps every output equal?

### 11. A value chosen because the tests pass is a smell

**Rule.** State the property a size is meant to give. Then make it hold at any value, or derive the
bound ([principle](ENGINEERING_PRINCIPLES.md#let-work-flow-through-bounded-stages)).

**Seen.** A send history of depth 4 was used because the tests found no mismatch at 4. A longer run of
losses would still have hidden a leak. Reading the sender's whole record removed the constant (#458).

**Check.** Which invariant does the constant protect, and does it hold at any value? Does a test drive
past it? Do the tests pass with it set to 1?

### 12. A test that passes the bound must judge what happens past it

**Rule.** Assert what the protocol requires past the bound, not what the code does there. Recording the
result locks the defect in.

**Seen.** A test let `replay_timeout` pass, then asserted a partial table followed by End-of-RIB: the
sequence that makes a router sweep every block not yet replayed (RFC 4724 §4.2). It passed for weeks
(#282, ADR-062).

**Check.** By the RFC, what does the peer do with what it gets there? Would the operator accept that? Did
the expected value come from running the code?

### 13. A latency bound measures the scheduler, not the design

**Rule.** Don't let wall time decide an ordering or fairness test. Record the order of the events and
assert on that. When a time bound does fail, find where the time went before changing the test: the
delay may be real, in another stage.

**Seen.** "One change waits little behind a batch" passed locally at 40 ms and failed in CI at 580 ms. The
lock was fair; the batch was parsing 4 MiB on an async worker (#469, ADR-064). The test now counts the
holds a change waits through. "A slow reader gets every line" failed once in CI with lines dropped: the
daemon rightly stops waiting for a reader that takes nothing for a second (ADR-094), and on a loaded
runner the test's own reader, or the whole machine, had stopped that long. Freezing the test for 1.5 s
reproduces it. The test now measures its premise (its reader's longest gap, and how late a 10 ms
watchdog wakes) and runs again only when that shows a stop (#253).

**Check.** Which order or count does the time stand for? Is the precondition ("the writer is queued")
observed, or assumed from the order of two lines? On a failure, re-run with pinned CPUs and busy loops.

### 14. Performance evidence names its build

**Rule.** Every figure states the build profile, the machine and the load. Debug figures aren't daemon
behaviour.

**Seen.** The observe lab built debug by default and reported lock holds of 6.5 to 14.9 ms (p99) against a
2 ms budget. Release measured about 2.1 ms (#470).

**Check.** Where did the binary come from, and is the profile written beside the number?

### 15. A fix to an ordering invariant needs a model of every path

**Rule.** For "X never happens before Y", list every structure the work can travel through. Enforce the
invariant in one place, and test it with a randomized, independent model, also against the **previous
version of the fix**.

**Seen.** The first barrier that held End-of-RIB for the replay tracked queued changes only. Changes
absorbed into a table walk bypassed it, and the model found that it had added a livelock (#467).

**Check.** Can the work be queued, merged or deferred where the check doesn't look? Does the scheduler
ever choose work the invariant won't let it send? Does the model fail against the previous attempt?

### 16. A negative control's margin must come from the defect

**Rule.** When a control fails a check by some time or size, name what produces that margin. If it is a
cost beside the defect, the control goes blind when that cost is fixed.

**Seen.** A control relied on a hold passing 42 ms. Most of that was hash-table growth, not the defect.
When ADR-071 removed the growth, the control passed the defect.

**Check.** Would the control still fail if every other cost were zero? When a change removes a cost, look
for tolerances that allowed for it.

### 17. When a wait has two deadlines, test that the configured one decides

**Rule.** Where the effective bound is the smaller of two, write a test in which the configured value is
the larger, and check that raising it lengthens the wait.

**Seen.** Each close also expired after a fixed 5 s, so a `shutdown_deadline` above 10 s changed nothing.
Every test used a short one. A lab router lost a Cease (ADR-075).

**Check.** Does a constant, a second timer or a caller's timeout also bound this wait?

### 18. A harness retry must leave no trace the test can see

**Rule.** Before repeating a step that failed for the harness's own reasons, put back everything the
attempt changed.

**Seen.** A start that found its port taken had already used up the planned-restart record (#455) or begun
a new store (#500), so the retry was a different test. It failed 2 of 60 runs, only beside another test
process.

**Check.** What does the retried step read or change on disk before it fails? Does a test force the retry
(`Site::offer_first` with a held port)?

### 19. Test a bound with every lock that stands in front of it

**Rule.** "Waits for one hold" is true only if nothing the caller takes *before* that lock is held longer.
Run the test in each configuration that adds such a step, and count at the step it queues on first.

**Seen.** A bound was tested without the originated-route store. With it, a change waited for the whole
batch on the store's journal, 386 ms against 3 ms, and the state lock's trace showed no wait (#523).

**Check.** What does the caller take before the lock the test traces? Which settings add a step?

### 20. A thread-local log subscriber sees only callsites its thread reached first

**Rule.** A test that asserts on logs can't rely on `set_default` if another test in the process reaches
the same spans or events. Give it a binary with one test, or install a global subscriber first:
`guard_interest`, in ironbgpd's `log_capture` and in the log tests of ironbgp-session and ironbgp-rpki.

**Seen.** `tracing` caches per process whether a callsite is wanted, and with one subscriber registered it
asks the thread that gets there first. A control test with no subscriber got there first, and the WARN
lost its `peer=`: 4 of 2,000 runs under `cargo test`, never under nextest (#535, #541). The RPKI tests had
no guard, and lost a whole warning the same way (2026-12-23).

**Check.** Which callsites do the assertions need, a span's included? Does a test force the bad order by
having another thread reach them first?

### 21. A shared image tag can run another branch's binary

**Rule.** A run names the build it tests and records which one ran. On a shared Docker host, give each run
its own `IRONBGP_E2E_IMAGE_TAG`, and keep the image IDs the harness logs.

**Seen.** Parallel worktrees all used `latest`, so one tested another branch's daemon or mock peer. Every
image now resolves through `tools/ironbgp-e2e/src/images.rs`.

**Check.** Does the result say which image IDs ran, mock peers included?

### 22. A mutant is seen only on the thread that activated it

**Rule.** `daemon::mutants` is thread-local. Run the control on a current-thread runtime, or capture the
mutant where it is activated and pass it to the thread that reads it. Assert the exact failure you
expect.

**Seen.** #548's first controls ran on a multi-threaded runtime and would have tested the correct code.
Another waited on a counter the setup had already raised, so it looked before the mutant acted.

**Check.** On which thread is the mutant read? Is each counter measured from a baseline taken just before
the step?

### 23. A polled file is replaced whole, never rewritten in place

**Rule.** If the code under test reads a file on its own schedule, write a temporary file and rename it.
`std::fs::write` truncates first, and an empty or missing file may be a valid input.

**Seen.** The exporter read `marks.log` between the truncation and the write, and judged the run with no
marks.

**Check.** Can the code read the file in between, and would that mean something? If a step can't be
atomic, make the state in between unreadable, not absent.

### 24. A documentation address can be on this host

**Rule.** If a test needs an address it can't bind or reach, or any other property of the host, find one
and confirm the property. If none qualifies, fail loudly: never skip or pass.

**Seen.** A test took 198.51.100.1 as unbindable until a lab's bridge used it. The daemon started, and the
test called that a timeout. Its control assumed 127.0.0.2 binds, which macOS doesn't give. Properties can
also change during a run, so the verdict ends on the outcome itself.

**Check.** Which property of the host does the test or its control rely on: a free port, an absent address,
a missing route or file? Is it confirmed first?

### 25. Compare stamps only within one lock's order

**Rule.** A stamp a waiter takes after it wakes is late. That is harmless against events of the same lock,
but not against another lock's. To compare the two, stamp the hand-over in the holder, before it
releases.

**Seen.** A change stamped its own grant, was preempted, and the trace counted two holds of another lock
where the daemon's counter said none: 33 of 60 runs under starvation (#523).

**Check.** Are stamps from different locks compared? Is each taken where the event happens, under the lock?

### 26. "Healthy" has to mean what the test does next

**Rule.** A readiness check observes the thing the test relies on next. Answering a CLI, or listing a
configuration, isn't serving.

**Seen.** FRR answered `vtysh` while `bgpd` still refused its neighbors for a second or more. ironbgpd lost
its only dial and waited 120 s, and retries reported it as `FLAKY`. The check now waits for the neighbor
to leave Idle (#253).

**Check.** Does the check observe the event the next step needs, or an earlier one? Stretch the gap between
them on purpose, and run the old and the new check.

### 27. A paused clock stops only tokio's

**Rule.** A deadline that a tokio timer waits for is a `tokio::time::Instant`, compared with
`tokio::time::Instant::now()`. `std::time::Instant` keeps running in a test that pauses the clock.

**Seen.** The Restart Time deadline came from the standard library's clock and its timer ran on tokio's.
Under load the setup took over a second, and the deadline fell after the moment the test checked (#253).

**Check.** Does a paused-clock test reach `std::time::Instant::now()`, or an `Instant` turned into tokio's
with `.into()`? Put `tokio::time::advance` or a real delay before the step.
