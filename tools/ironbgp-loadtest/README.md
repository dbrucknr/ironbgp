# ironbgp-loadtest

Four harnesses against a real `ironbgpd`:

- `loadtest`, described below: full tables from an MRT dump (**PR-1**).
- `equivalence`: one multi-peer workload replayed into two builds, requiring
  identical state, for changes meant to leave behaviour alone. See
  [`equivalence`](#equivalence-does-a-change-alter-behaviour).
- `soak`: seeded, synthetic multi-peer churn judged by what the peers receive
  (**PR-6**'s multi-peer criteria; the 24-hour release-gate run is
  [`lab/soak`](../../lab/soak/README.md)'s). See
  [Churn and soak harness](#churn-and-soak-harness-soak).
- `headtohead`: the same full-table workload against `ironbgpd`, BIRD, FRR
  and GoBGP. See [`HEADTOHEAD.md`](HEADTOHEAD.md).

## Full-table load harness (`loadtest`)

Multi-peer full-table load harness for `ironbgpd`. It exists to produce the
evidence [`PRODUCTION_READINESS.md`](../../PRODUCTION_READINESS.md) **PR-1** asks
for: when the daemon is busy with heavy work for one peer, do *other* peers
keep their KEEPALIVEs, and does the management plane keep answering?

It spawns a real `ironbgpd`, connects **N loader peers** that each announce
a full table from an MRT dump, plus one quiet **control peer** with a short
hold timer, drives the scenarios below, and measures from two vantage points:

| From outside (black box) | From inside (the daemon's own histograms) |
|---|---|
| Control peer: longest silence between daemon messages vs the `hold/3` cadence and the hold time | `ironbgpd_state_lock_hold_seconds{kind}` / `_wait_seconds{kind}` |
| gRPC `list_peers` latency, probed every 100 ms (`--probe-interval-ms 0` disables it) | `ironbgpd_event_loop_batch_events` |
| Peak RSS (`ps`, every 500 ms) | `ironbgp_session_event_send_blocked_seconds{peer}` |
| Daemon WARN/ERROR log lines | `ironbgp_session_keepalive_lateness_seconds{peer}` |

Each scenario is a *window*: `/metrics` is scraped at both ends and the
histograms are diffed, so every report covers exactly that scenario's work.
The control peer's verdict is **OK** (keepalives on cadence), **LATE**
(keepalives arrived, but later than 1.5× the cadence) or **FAILED** (silence
exceeded the hold time, or the session was lost). Silence is measured from the
last message heard, starting with the one that completed the handshake. The
process exits non-zero on any FAILED window or aborted scenario.

Every step that waits on the daemon — a bulk send, a gRPC call, settling — has
a deadline of `--timeout-secs` (300 by default). A daemon that stops reading or
answering aborts the run with that step named.

`event_send_blocked` is how long events waited for the daemon's event loop,
one sample per blocked episode. Since issue #102 the session task is not parked
meanwhile: it stops reading that peer but keeps running timers and writes.

### Scenarios

| Name | What it does |
|---|---|
| `idle` | No load. Validates the measurement itself: the control peer must see keepalives at the negotiated cadence, a third of the hold time, or up to a quarter sooner (RFC 4271 §10 jitter). |
| `converge` | Every loader sends the full table simultaneously. |
| `cow` | Loader 0 churns a small prefix set (withdraw + re-announce) twice: alone, then while a client continuously streams `watch_routes` snapshots. Compare the two reports — it tests whether a management client holding a RIB snapshot makes the next mutation clone the whole RIB under the write lock. |
| `teardown` | Loader 0 vanishes abruptly (TCP close, no NOTIFICATION) while holding a full table. |
| `reconverge` | Loader 0 returns and re-sends the full table into an already-populated RIB. |
| `export` | Flips one loader's export policy reject→accept (full Loc-RIB dump to it) then back (full withdraw). **Needs ≥ 2 loaders**: a prefix is never advertised back to the peer its best path came from, so with one loader there is nothing to send. |

Not yet covered (PR-1 exit criteria): Graceful Restart recovery, route
refresh, and RPKI cache replacement (needs `mock_rtr_server`).

### Running

Peers are identified by **source IP**, so every simulated peer needs its own
address.

**Linux:** all of `127.0.0.0/8` is loopback — nothing to do.

**macOS:** only `127.0.0.1` exists. Add aliases (needs sudo), run, then remove
them:

```bash
for n in 2 3 4; do sudo ifconfig lo0 alias 127.0.0.$n up; done
# … run the harness …
for n in 2 3 4; do sudo ifconfig lo0 -alias 127.0.0.$n; done
```

The harness checks this up front and prints these exact commands if an
address cannot be bound. Alternatively pass `--source-addrs a,b,…` (all but
the last are loaders, the last is the control peer) to use addresses you
already have, e.g. `127.0.0.1` plus a LAN address for a one-loader run.

```bash
cargo build --release -p ironbgpd -p ironbgp-loadtest

# Two full-table loaders + control peer (loaders .2 .3, control .4):
./target/release/loadtest --mrt latest-bview.gz

# Quick smoke run on the first 20k prefixes:
./target/release/loadtest --mrt latest-bview.gz --limit 20000

# One scenario, daemon at debug logging:
./target/release/loadtest --mrt latest-bview.gz --scenarios teardown \
    --daemon-log 'ironbgp_session=debug,ironbgpd=debug,warn'
```

`--mrt` takes any RIPE RIS / RouteViews `TABLE_DUMP_V2` file (`.gz` ok):
`curl -O https://data.ris.ripe.net/rrc00/latest-bview.gz`. IPv4 unicast only.
Run `loadtest --help` for every option. The generated daemon config and log
land in `--work-dir` (default `target/loadtest`).

### Reading the output

```
━━ initial convergence (2 loaders × 1133510 prefixes) (6.20 s)
  control peer   2 msgs, longest silence 3.00 s (expected 3.00 s, hold 9.00 s) → OK
  gRPC list_peers 40 probes (0 failed): p50 210 ms, p99 1.94 s, max 1.94 s
  write-lock hold by call site
    kind                          count        total          max
    event_batch                    5686       3.09 s       ≤ 2.50 s
```

- **max** is an *upper bound* — the smallest histogram bucket containing every
  sample in the window — not an exact maximum. Buckets run 100 µs … 30 s.
- **count** for `event_batch` is the number of times the event loop took the
  lock, not the number of UPDATEs; see the `event-loop batches` line for how
  many events were coalesced per hold.
- A window shorter than the keepalive interval can show "0 msgs"; that is
  normal, not a stall. Judge the idle-baseline window first.

### Known limitations

- **Identical tables.** Every loader announces the same dump, so best-path
  selection is a tie-break rather than real multi-upstream churn. The lock
  and event-loop costs are representative; best-path churn is not.
- **Loopback.** No real link latency or loss.
- **The harness perturbs what it measures.** The 10 Hz `list_peers` probe is a
  real management client. Before GH #106 it forced RIB copies on a loaded table
  (see `CHANGELOG.md`); that is fixed, but it still takes the state read lock.
  Treat it as a realistic background client, not a zero-cost observer.
- **Daemon metrics were unreliable under load** (found by this harness; fixed
  in GH #105). The event loop used to call its metrics hooks only for the first
  event of each coalesced batch, so gauges went stale and `session_up` could
  stick at 1. The harness still settles on Loc-RIB size and reads per-peer
  state over gRPC rather than trusting a single gauge, and it prints a
  `METRIC DISCREPANCY` note whenever a gauge disagrees with the daemon's own
  state, so a regression is visible.

## `equivalence`: does a change alter behaviour?

A second binary in this crate, for changes meant to leave behaviour alone
(performance work, refactors). It replays one workload into a baseline build
and a candidate build and requires identical state after every phase:

1. Loaders send their tables one after another. Each replays a **different**
   collector peer's table from the dump (the fullest peers, each route chosen
   by its MRT Peer Index), so best-path selection works on real differences in
   AS path, ORIGIN, MED and next hop.
2. Loader 0 drops; 3. it returns and re-sends; 4. loader 1 withdraws half its
   prefixes; 5. loader 2 re-announces with another collector peer's routes.

Compared after each phase: every Loc-RIB best route with its attributes, and
every peer's received / accepted / advertised counters.

### What a peer is sent (`--observer`, `--churn`, `just wire-diff`)

With `--observer`, a further peer with an accepting export policy records
every UPDATE it is sent, and the two builds must have sent it the same
thing: per prefix, the ordered list of announcements (exact path-attribute
bytes) and withdrawals, each tagged with the step it arrived in, the steps
of its End-of-RIB markers, and its byte-exact final view (which must also
hold exactly the Loc-RIB's exportable prefixes). How prefixes are packed into
UPDATEs, their order within a message, and the order between prefixes are
not compared: two correct runs may differ in them. The order of attributes
within an UPDATE, an unchanged route sent again, and a needless withdrawal
are compared. Each step ends at a barrier: the observer holds exactly the
exportable Loc-RIB prefixes, including a sentinel route the daemon queued
after everything the step changed (the reasoning is in the module
documentation of `src/bin/equivalence.rs`). No timer is involved, and the
observer has no MRAI (the daemon's default), so nothing waits for one.

`--churn` (implies `--observer`) adds five phases: 6. the observer's export
policy rejects everything, 7. then accepts again; 8. loader 0, which has
advertised Graceful Restart since phase 3, drops, and the daemon keeps its
routes as stale (RFC 4724 §4.2); 9. it returns with the Restart State bit and
re-sends three quarters of its view; 10. its End-of-RIB removes the rest. The
only export-policy change the management API offers is the default action,
so phases 6 and 7 toggle it; no API or configuration reaches a policy term
that rewrites communities.

`just wire-diff` is `just equivalence … --churn`. `just wire-diff-control`
is its negative control: it builds a throwaway worktree of `HEAD` with one
line added to the daemon's outbound encoding, so that 198.18.0.1/32 (a
sentinel route) is announced with one extra community, 64512:1, and passes
only if the comparison reports `DIFFERENT`. The route is withdrawn when
loader 0 drops in phase 2 and never sent again, so only `observer-stream`
and `observer-attrs` catch it; the Loc-RIB and the final view are
identical.

```bash
# This tree against main, full table (about 2 minutes):
just equivalence ./latest-bview.gz
# Everything a peer is sent, through the churn phases, against main
# (200k prefixes: about 2 minutes; full table, 4 loaders: about 8 minutes
# and 5 GB in the harness, plus the builds):
just wire-diff ./latest-bview.gz main --limit 200000
# The negative control, which must report DIFFERENT:
just wire-diff-control ./latest-bview.gz HEAD --limit 2000
# A build against itself: the workload and its barriers are deterministic.
./target/release/equivalence --mrt ./latest-bview.gz --churn \
    --baseline-bin target/release/ironbgpd --candidate-bin target/release/ironbgpd
```

A deliberately broken build (ORIGIN preference reversed) is reported as
`DIFFERENT` with the prefixes whose winner changed, even on 300 prefixes.

---

## Churn and soak harness (`soak`)

The first stage of [issue #236](https://github.com/dbrucknr/ironbgp/issues/236),
for gate **PR-6** in [`PRODUCTION_READINESS.md`](../../PRODUCTION_READINESS.md).

**A passing smoke or bounded run is not readiness evidence.** The states are
separate, and the issue and the gate stay open until the last two are done:

| State | What it takes | Status |
|---|---|---|
| Harness implemented | seeded workload, tested assertions | yes |
| Smoke and bounded runs pass | today's required checks, with known failures reported as expected | passes against today's `main`; says nothing about readiness |
| Combined candidate verified | the open fixes merged, their hooks required, runs passing | partly: the #164 and #237 hooks (both issues closed) and the four #281 hooks are required; no run with the revised #281 checks yet; see [the release gate](#c-release-gate-the-uninterrupted-soak) |
| [Release gate](#c-release-gate-the-uninterrupted-soak) | an uninterrupted soak of at least 24 hours, and a longer one, by hand on a dedicated machine | outstanding |

No MRT file is needed: the workload is synthetic
(documentation AS numbers and next hops, prefixes under `10.0.0.0/8`) and a
seed fixes the sequence of operations, though not their timing.

### What counts as success

A step succeeds only when every healthy observer peer's table, **built from the
UPDATEs it read off the wire** and emptied when its session is lost, matches the
expected prefixes *and attributes* with nothing missing, stale or wrong, within
a deadline. A successful RPC and `ListOriginatedRoutes` are not evidence. The
expected tables come from the workload's own model and RFC 4271 §5, and the
harness has its own BGP codec, so a mistake shared by the daemon's encoder and
decoder cannot hide.

### Peers and workload

| Peer | Source address | Role |
|---|---|---|
| `source-1`, `source-2` | `127.0.0.2`, `.3` | eBGP, announce and churn; `source-1` also carries the routes whose RPKI state changes |
| `observer-ebgp`, `observer-ibgp` | `.4`, `.5` | receive only |
| `slow-peer` | `.6` | eBGP observer that stops reading |
| `faulty-source` | `.7` | announces, then sends malformed messages |
| `rejected-open`, `fsm-error` | `.8`, `.9` | one-shot [#164](https://github.com/dbrucknr/ironbgp/issues/164) hooks |

A **generic external controller** keeps a desired set of originated routes. It
is level-triggered, following the reconcile workflow of
[#237](https://github.com/dbrucknr/ironbgp/issues/237#issuecomment-7285308580):
read the inventory, compare every prefix and every attribute a request can set,
originate what is missing or different, withdraw what is extra, then read again.
It remembers nothing about what it sent and assumes it is the only writer. The
inventory is its working state, never the harness's evidence.

A mock RTR cache (RFC 8210) changes VRPs with Serial Notify. All management
connections are made by one function, `connect_management`, so secure transport
can be added there.

Each cycle runs, in a seeded order: source churn; controller reconcile; a source
session reset (with or without a NOTIFICATION); an observer reset with routes
changing meanwhile; RPKI changes (NotFound → Invalid → Valid → NotFound);
treat-as-withdraw UPDATEs (RFC 7606); a bad message header; changes the
controller never heard of; calls with ambiguous outcomes; and, every
`slow_every` cycles, the slow peer. After the cycles come the hooks, then an
import restriction followed by a daemon kill and restart, in which the
controller replays its full desired set. No restart preservation of originated
routes is assumed, with or without Graceful Restart, which the harness does not
negotiate.

The two controller steps change nothing but the daemon's inventory or the
controller's connection, with no restart, and first show at the observers that
the fault is real:

- **missed events**: routes are removed, added and altered by someone else, one
  alteration per settable attribute; one ordinary reconcile must find exactly
  those;
- **ambiguous outcomes**, through a relay that loses one direction: applied but
  never acknowledged; never delivered; a change cut part way; and an abandoned
  call landing after the controller has moved on (sent by a second client).

### Required checks

A run fails (exit 1) if any check fails **or never ran**, if the workload
aborts, or if the daemon cannot be kept running; exit 2 means the harness could
not start. Judging resource growth needs at least 5 cycles.

| Check | Fails when | Smoke bound |
|---|---|---|
| `downstream-no-missing-routes`, `-no-stale-routes`, `-attributes-match` | an observer's table differs at the deadline | 30 s |
| `announce-latency-bounded`, `withdraw-latency-bounded` | a change takes longer, even if it arrives | 10 s |
| `readvertisement-within-mrai-bound` | see below | ≤ 55 s after the previous advertisement |
| `rejected-routes-never-advertised` | an observer is ever sent an RPKI-Invalid or only-malformed route | |
| `export-reject-peers-sent-nothing` | a source is sent any route | |
| `healthy-peer-silence-bounded` | a healthy peer hears nothing from the daemon for too long (hold 9 s) | 6 s |
| `no-unexpected-session-reset` | a session ends that the harness did not end | |
| `daemon-messages-well-formed` | anything the daemon sends, in the handshake or after, has a bad header, a length its type does not allow (a KEEPALIVE is 19 octets, an OPEN ends with its parameters), an unexpected type, or a malformed UPDATE | |
| `daemon-stays-running` | the daemon is gone when a step ends or when the harness stops it | |
| `rss-bounded` | peak RSS over the cap, or the median settled RSS of the last third of cycles exceeds that of the first third by too much (first cycle excluded) | 512 MiB; +64 MiB |
| `open-descriptors-bounded`, `threads-bounded` | same comparison | +4 |
| `recovery-source-reset`, `-observer-reset`, `-daemon-restart-full-replay` | tables do not become exact again | |
| `malformed-update-treat-as-withdraw` | the routes stay, or the session drops | |
| `malformed-header-reset-and-recovery` | no NOTIFICATION 1/1, routes stay, or the peer cannot return | |
| `rpki-change-revalidates` | validity changes do not reach observers without a new BGP UPDATE | |
| `controller-corrects-missed-events` | drift is not shown downstream, not corrected, or not exactly what the controller redid | |
| `controller-recovers-ambiguous-rpc` | the tables do not end up exact after any of the four cases, or the controller redid the wrong amount | 2 s RPC timeout |
| `slow-peer-held-others-unaffected` | the daemon ends the session of a peer that stopped reading for less than its `SendHoldTime`, the peer's queue never backs up, or others suffer | 5 rounds after it backs up; at most 100 rounds or half the `SendHoldTime` |
| `slow-peer-recovers` | once it reads again, the peer does not reach the current table, withdrawals included, on the same session, or the daemon still reports work pending for it | converge deadline + 45 s |

**MRAI.** `ironbgpd` holds back another advertisement of a prefix to an
external peer for 30 s, flushing every 15 s (RFC 4271 §9.2.1.1 allows this;
§10 suggests 30 s). A prefix an external observer was sent less than 30 s ago is
therefore not waited for: it becomes an obligation with its own deadline.
Withdrawals, first advertisements and everything toward internal peers are held
to the ordinary bounds. What `ironbgpd` re-sends when a session is lost, and
in a table dump, skips the interval
([#180](https://github.com/dbrucknr/ironbgp/issues/180)): a held-back value
can then arrive early. The harness bounds only how late it is, so it does not
judge this.

**An old value released late.** The daemon may send a held-back older value
just before a change reaches it, which restarts the interval. When a peer is
sent exactly what the change replaces, between the change and 500 ms after the
harness starts waiting, the new value is due 55 s after that instead. The
evidence counts how often this happened. The harness cannot tell a timer release
from any other re-send of that value, so the count is not a count of timer
releases, and after a re-send that does not start the interval (#180) it allows
more than the daemon needs. A daemon that wrongly repeated the old value in
that span would be allowed the same wait.

**Slow peer.** Each round replaces 100 large originated routes while the slow
peer does not read. Since PR #379 (#281 part 2) a full outbound queue never ends
a session: the work waits for room, built from the Adj-RIB-Out when it is sent,
and only the RFC 9687 `SendHoldTimer` closes a peer that stops reading. Its
default is the greater of 8 minutes and twice the negotiated `HoldTime` (§6),
480 s here, and `ironbgpd` has no setting for it. So the step keeps the
stall far shorter than that and asserts that the session is kept: the daemon
still reports it Established, its queue backs up
(`ironbgpd_bgp_outbound_queue_full_total` rises), and the others converge on
time. The last round stays when the peer reads again, so the table it must
reach is not the one it had when it stopped: matching it shows that what was
owed arrived, withdrawals included, on the same session (the daemon's uptime
for it covers the stall). The end of a stall that lasts is the
`stalled-peer-closed-by-send-hold-timer` hook's.

**Timing of verdicts.** Latency, lateness and the re-advertisement deadline are
judged by when each UPDATE arrived, never by when the harness looked at the
table. A change that never arrived fails latency however short the wait; a
session is judged for silence and unexpected loss before the harness itself
closes or pauses it; and nothing is left unjudged when a run ends. What is kept
for the whole run (peak RSS, and what each peer was sent) is judged again after
the daemon is stopped, so the RSS cap also covers the drain, the probes and the
restart. Peak resource figures are the highest of one-second samples.

**Results from harness commits before this rule** (source tree `3976877`, pushed
head `fc447a8` and earlier) cannot be relied on for the re-advertisement check:
a held-back advertisement passed if it was there at the next look, however late.

**Results from `581c472` and earlier** also did not check the length of a
KEEPALIVE or OPEN or of an empty community attribute, did not record malformed
handshake messages, and judged the RSS cap only up to the end of the cycles. The
peaks in the runs below are all under the cap; what the daemon sent in them
cannot be re-checked.

`soak`'s assertions have their own tests: injected missing, stale, wrong and
late routes are caught, including end to end over TCP against a scripted
stand-in for the daemon (`src/soak/converge.rs`, `table.rs`, `checks.rs`).

### Running

Peers are identified by source address, so `127.0.0.2`–`.9` must be bindable.
On Linux they are. On macOS add `lo0` aliases first (needs sudo), or run in a
Linux container:

```bash
just soak                                   # smoke: about 12 minutes
just soak --mode long --duration-secs 3600  # bounded long run
./target/release/soak --list-hooks          # what is not yet required
./target/release/soak --require 164         # require the hooks waiting on an issue
./target/release/soak --reproduce tools/ironbgp-loadtest/fixtures/batch-larger-than-update-channel.toml
./target/release/soak --fail-fast --daemon-bin <broken daemon>  # a negative control: stop at the first failure
./target/release/soak --help                # every option
```

Run it unprivileged. With `CAP_NET_ADMIN` the daemon would install the
synthetic routes in the host's routing table; the harness refuses unless given
`--allow-kernel-routes` (use a throwaway network namespace).

| Preset | Originated / per source / RPKI routes | Ends after |
|---|---|---|
| `smoke` | 300 / 200 / 50 | 6 cycles |
| `long` | 4000 / 4000 / 500 | `--duration-secs` (default 3600) |

These sizes exercise behaviour over time. They are **not** a capacity test; the
supported envelope is PR-1's.

**Ports.** The harness cannot hand the daemon a bound socket, only port numbers,
so it holds them until just before starting it. If something else on the host
takes one in between, and the daemon's log says so (`Address already in use`),
the first start is made again on new ports, three attempts in all; each failed
attempt's log is kept and the retry is recorded in the summary. Nothing else is
retried: not another failure, and not a restart once the workload has begun. A
daemon that does not name the port is not retried either; up to `2c7709a` it
does not for its gRPC port.

`--strict-xfail` also fails the run when a hook expected to fail passes, so that
it gets promoted to a required check. `SIGINT`/`SIGTERM` still write the
evidence, marked aborted.

No CI workflow runs the harness.

### Evidence

Written to `--out` (default `target/soak/<mode>-<seed>-<time>`):

| File | Contents |
|---|---|
| `summary.json`, `summary.md` | verdict; every parameter and the seed; commit and whether the tree was dirty; rustc, OS, CPU, cores, memory, load average; every check and hook; latency percentiles; peak and per-cycle resources; daemon warning and error counts |
| `resources.csv` | RSS, threads and descriptors once a second |
| `events.log` | timestamped steps, and the table differences of any that did not converge |
| `ironbgpd-N.log`, `ironbgpd.toml` | daemon logs (one per start) and config |

### (a) Runs against today's daemon

All the required checks above.

Harness source tree `2f2e64f` (`git rev-parse HEAD:ironbgp-loadtest/src`,
commit `c47222b`), daemon as on `main` at `2c7709a`, 2026-11-30. Release build
in a Linux container (arm64, 12 vCPUs, 10 GiB) on an Apple M2 Max that other
builds share; each run records its load average. **These are functional results,
not a baseline.**

| Run | Verdict | Required checks | Elapsed | Cycles / steps | Peak RSS | Threads / descriptors |
|---|---|---|---|---|---|---|
| `smoke`, seed 236, three times | PASS | 25 of 25 | 224–226 s | 6 / 167 | 96–113 MiB | 13 / 25–26 |
| `smoke`, seeds 1, 2, 3, 4, 5, 7 | PASS | 25 of 25 | 224–230 s | 6 / 167 | 102–115 MiB | 13 / 25–27 |
| `long --duration-secs 300`, seed 7 | PASS | 25 of 25 | 421 s | 20 / 516 | 191 MiB | 13 / 26 |
| `long --duration-secs 900`, seed 11 | PASS | 25 of 25 | 1052 s | 57 / 1456 | 205 MiB | 13 / 26 |

Each run had the same hook outcomes: 7 `XFAIL`, 5 `SKIPPED`.

| seed 11 long run latency | Samples | p50 | p99 | Max |
|---|---|---|---|---|
| announcement or change | 1,951,589 | 31 ms | 2.10 s | 2.22 s |
| withdrawal | 1,583,325 | 22 ms | 147 ms | 181 ms |
| MRAI-eligible re-advertisement | 998,251 | 59 ms | 9.0 s | 40.3 s |
| reconnect after a reset | 201 | 2.02 s | 2.07 s | 2.14 s |

Across the smoke runs withdrawals took at most 150 ms and re-advertisements at
most 36.3 s. The 2 s tail on announcements is the controller's own RPC timeout
in the cut-batch case, which the measurement includes. Reconnects wait out the
daemon's 2 s `connect_retry_time` set by the harness. Settled RSS in the seed 11
run moved between 133 and 194 MiB over 57 cycles, with the last five cycles
(175–194 MiB) among the highest; 15 minutes is too short to tell a leak from
allocator behaviour.

The runs pass; they cover these seeds and timings only. A seed fixes the
operations, not when they happen, and two false verdicts below depended on
timing.

**Earlier results are invalid** for `readvertisement-within-mrai-bound`, and so
is any "25 of 25" that includes it: see "Timing of verdicts" above. Later
commits had two false failures, both since fixed:

- *A wait for a value that a later change had replaced was never ended.* With
  one pause in the harness shortened by 0.35 s to force the timing, the old
  logic failed 2 of 2 smoke runs (seed 236) on the recorded prefix and
  observers, and the fixed logic passed 2 of 2. A regression test fails without
  the fix.
- *A 5-minute `long` run on `11b3559` (seed 7)* failed
  `announce-latency-bounded` and `readvertisement-within-mrai-bound`; see "An
  old value released late". With a 6 s pause added between the two halves of
  the cut batch, the old harness failed 3 of 3 runs on the first check, and the
  two that ran to the end on both. On one route the old value arrived 0.458 s
  after the change and the new one at 30.474 s. In the recorded failure the
  slowest change took 31.98 s, 30.00 s after the early advertisement that the
  same report places 1.98 s after the change.
- *What that does not show.* The corrected harness passed 8 of 8 runs with the
  same pause, but no verdict in them depended on the later deadline. It no
  longer waits at that step, and where logged, the next step's session loss
  then made the daemon send the held value early (#180). That the later
  deadline itself judges correctly is shown by unit tests only.

#### Against `main` at `30aec5ae`

Harness at `ad26380` (source tree `168c8331`), daemon built from `main` at
`30aec5ae` (with #292–#295 and #297), 2026-11-30, same shared host. Functional
results, not a baseline.

| Run | Verdict | Required checks | Elapsed | Cycles / steps | Peak RSS |
|---|---|---|---|---|---|
| `smoke`, seed 236, three times | PASS | 25 of 25 | 190 s | 6 / 168 | 101–116 MiB |
| `smoke`, seeds 1, 2, 3 | PASS | 25 of 25 | 190 s | 6 / 168 | 86–110 MiB |
| `long --duration-secs 300`, seed 7 | PASS | 25 of 25 | 387 s | 20 / 517 | 179 MiB |
| `long --duration-secs 900`, seed 11 | PASS | 25 of 25 | 1002 s | 58 / 1481 | 223 MiB |

Each had the same hook outcomes: 6 `XPASS`, 3 `XFAIL` (#231, and #281 twice) and
3 `SKIPPED`. None was required, and these are not all equally strong:

- recovery after a rejected OPEN and an FSM error (#164), the management
  overflow, and the restriction surviving a restart (#237) were asserted;
- `readiness-endpoints` and `task-metrics` (#235) only show that `/readyz`
  answers and that a task metric exists;
- two `SKIPPED` reasons are out of date for this daemon: it has an instance ID
  (#237) and a TLS management mode (#232), which the harness does not yet
  assert or use.

These runs did not record whether any verdict depended on the later deadline of
a released value; that remains shown by unit tests only.

#### With four hooks required (`f4032c17`)

Harness at `f4032c17` (source tree `aa4e83a`), daemon with the sources of `main`
at `30aec5ae`, 2026-12-01, same shared host. Functional results, not a baseline.

| Run | Verdict | Required checks | Elapsed | Cycles / steps | Peak RSS |
|---|---|---|---|---|---|
| `smoke`, seed 236, three times | PASS | 25 of 25 | 190–191 s | 6 / 168 | 79–107 MiB |
| `smoke`, seeds 1, 2, 3 | PASS | 25 of 25 | 190–191 s | 6 / 168 | 93–105 MiB |
| `long --duration-secs 300`, seed 7 | PASS | 25 of 25 | 402 s | 19 / 493 | 166 MiB |
| `long --duration-secs 900`, seed 11 | PASS | 25 of 25 | 1003 s | 55 / 1409 | 206 MiB |

In each, the four required hooks passed, 2 hooks were `XPASS` (existence only,
#235), 3 `XFAIL` (#231, and #281 twice) and 3 `SKIPPED`. Of the eight fixtures,
the four now required print `PASS` and the other four `REPRODUCED`. No daemon
log recorded a panic. As before, the runs did not record whether any verdict
depended on the later deadline of a released value.

**The two review findings end to end** (`smoke`, seed 236). The old harness is
`581c472`:

| Injected | Old harness | `f4032c17` |
|---|---|---|
| a daemon copy whose KEEPALIVEs after the handshake are 20 octets | PASS | FAIL: `daemon-messages-well-formed`, and `healthy-peer-silence-bounded`, since a malformed message is no sign of life |
| a wrapper holding about 700 MiB at the daemon restart only (peak 669 MiB, cap 512 MiB) | PASS | FAIL: `rss-bounded` |

#### Against `main` at `d07b3d1c` (`23c2a487`)

Harness at `23c2a487` (source tree `f6e3ad4`), daemon with the sources of `main`
at `d07b3d1c` (with #302 and #304), 2026-12-01, same shared host. Functional
results, not a baseline.

| Run | Verdict | Required checks | Elapsed | Cycles / steps | Peak RSS |
|---|---|---|---|---|---|
| `smoke`, seed 236, three times | PASS | 25 of 25 | 190–191 s | 6 / 168 | 91–101 MiB |
| `smoke`, seeds 1, 2, 3 | PASS | 25 of 25 | 190 s | 6 / 168 | 100–116 MiB |
| `long --duration-secs 300`, seed 7 | PASS | 25 of 25 | 402 s | 19 / 493 | 219 MiB |
| `long --duration-secs 900`, seed 11 | PASS | 25 of 25 | 1018 s | 54 / 1385 | 242 MiB |

Hook outcomes in each run were as above. Of the eight fixtures, the five
required print `PASS` and the other three `REPRODUCED`. No daemon log recorded a
panic, and every `ERROR` line was the reset of a session whose outbound channel
overflowed.

#### A port race at startup (fixed)

One run in about 45 aborted as `ironbgpd not ready`: the harness had chosen
four ports, released them, and its own mock RTR cache was then given the metrics
port (both `38363` in that run's configuration). See "Ports" under "Running".

| Behaviour | Shown by |
|---|---|
| Nothing the harness binds can be given a reserved port | unit test only; the chance allocation cannot be forced in a run |
| A reported collision at the first start is retried | forced against real daemons: all four listeners at `30aec5ae`; metrics and BGP at `2c7709a`, whose gRPC collision stays a failure |
| Three attempts at most | forced (metrics, `30aec5ae`) |
| No retry once the workload has started | forced at the final restart (metrics); a collision the daemon survives there, by unit test only |
| A daemon that fails for another reason is not retried | a daemon that exits at once; unit test |

### (b) Required since their fixes merged

These were expected failures until #292, #295, #297, #304 and #379 merged. Each
is now a check like any other: anything but `PASS` fails the run, so a daemon
from before those changes fails. `NOT MET` fails it too, but says that the run
never reached the state the hook is for, not that the daemon is wrong.

| Hook | Issue | What passing shows |
|---|---|---|
| `recovery-after-rejected-open` | [#164](https://github.com/dbrucknr/ironbgp/issues/164) | after a NOTIFICATION for a wrong AS, a corrected OPEN from the same peer establishes within 15 s |
| `recovery-after-fsm-error` | #164 | the same after a second OPEN in Established. Inbound connections only: what the daemon dials is not watched |
| `overflow-from-management-changes-acted-on` | [#281](https://github.com/dbrucknr/ironbgp/issues/281) (PR #379); first #297 | a peer stops reading while only the management API changes routes, for far less than its `SendHoldTime`, then reads again. Its session stays up with no NOTIFICATION, its queue backs up, and it reaches the exact current table, withdrawals included, on the same session; the daemon then reports nothing pending for it. Until #379 this hook required the opposite, that the session end |
| `batch-larger-than-update-channel` | #281 (PR #379) | one observer stops reading, and its queue is filled until nothing leaves it any more. One originate batch of 1000 routes with distinct attributes, more UPDATEs than a session's queue holds, then reaches the reading observers, and that one once it reads again, each on the session it already had. If its queue could not be filled the hook is `NOT MET`: nothing was shown |
| `table-dump-larger-than-update-channel` | #281 (PR #379) | with 1000 distinct attribute sets in the table, each of 3 new sessions receives the whole table and stays up; its queue is full meanwhile (`NOT MET` if it never was) |
| `stalled-peer-closed-by-send-hold-timer` | #281 (PR #379), RFC 9687 | a peer that stops reading for good stays Established until its `SendHoldTime` (480 s here) runs out, then is closed, as the peer itself sees once it reads again (end-of-file or a reset on its socket, recorded within 10 s of the first recorded sign of the end; a NOTIFICATION on a connection left open fails): NOTIFICATION 8/0 if one is read, never Cease / Out of Resources; an error naming Send Hold Timer Expired is logged and the reason reported. The others receive every change meanwhile, and the peer, reconnected, the current table. It adds about 8.5 minutes to every full run |
| `restart-keeps-acknowledged-restriction` | [#237](https://github.com/dbrucknr/ironbgp/issues/237) | an acknowledged import rejection still holds after the daemon is killed and started again. Failed writes and a changed config file are not covered |
| `empty-fib-table-advertises-nothing` (`--reproduce` only) | [#300](https://github.com/dbrucknr/ironbgp/issues/300) | with routes installed into a table of their own and next hops resolved with `next_hop_table`, observers receive every route and `ListOriginatedRoutes` lists every origination. Installation into that table is not checked |

**How each was confirmed before it was required.** At harness `f4032c17`
(source tree `aa4e83a`), against a daemon with the sources of `main` at
`30aec5ae`, and against four copies of it each with one defect put back. A merged
fix or an `XPASS` was not taken as enough.

| Hook | Defect put back | With the fix | With the defect |
|---|---|---|---|
| `recovery-after-rejected-open` | no `ConnectRetryTimer` after rejecting an OPEN | passed 3 of 3 | failed 3 of 3, and in a full `smoke` run |
| `recovery-after-fsm-error` | no `ConnectRetryTimer` after an FSM error in Established | passed 3 of 3 | failed 3 of 3, and in a full run |
| `overflow-from-management-changes-acted-on` (its pre-#379 form: the session must end) | recording a stalled peer wakes nothing | passed 3 of 3 | failed 3 of 3, and in a full run, with five other checks |
| `restart-keeps-acknowledged-restriction` | stored policy not applied at startup | passed 3 of 3 | failed 3 of 3, and in a full run |

In the full runs the other three hooks still passed. The overflow check then
accepted any end of the stalled session. Passing runs usually read NOTIFICATION
6/8 (Cease, Out of Resources) from the daemon, but in some the connection ended
without the harness reading one, so the check did not require it. PR #379
removed that reset, and the hook now requires the opposite: see "Revised for
PR #379" below.

**Confirmed again on `main` at `d07b3d1c`** (harness `4c9f6d40`), after #302 and
#304. The four above passed 3 of 3 and failed 3 of 3 with their defects put back
(`--reproduce` only this time). `empty-fib-table-advertises-nothing`, given
`next_hop_table = 254`, passed 3 of 3; failed 3 of 3 on a copy resolving next
hops against `fib_table` again; and failed on `2c7709a`, where it was recorded.
On the first of those the daemon advertised nothing but still listed all 300
originations, so that the check also rejects an incomplete inventory is shown by
a unit test only.

**Revised for PR #379** (#281 part 2). With `--reproduce`, against a daemon
built from `main` at `5e34e4f`, and against three daemons that each break the
contract: one that drops what is pending when a queue is full instead of
waiting, one with no `SendHoldTimer`, and `main` at `4c20663`, just before
#379, which resets a peer whose queue is full. 2026-12-03, an x86_64 Linux host
shared with other builds and benchmarks. Functional results, not a baseline.

| Hook | `main` | Drops pending work | No `SendHoldTimer` | Before #379 |
|---|---|---|---|---|
| `overflow-from-management-changes-acted-on` | passed 3 of 3 | failed: session up, 100 missing and 85 stale | not run | failed: session ended, NOTIFICATION 6/8 |
| `batch-larger-than-update-channel` | passed 2 of 2 | failed: 744 missing, session up | not run | failed: session ended, NOTIFICATION 6/8 |
| `table-dump-larger-than-update-channel` | passed 2 of 2 | failed 3 of 3 connections: 793 missing, session up | not run | failed 3 of 3: session ended, NOTIFICATION 6/8 |
| `stalled-peer-closed-by-send-hold-timer` | passed 1 of 1: closed 550.6 s after the peer stopped reading, its queue first seen full at 91.3 s; no NOTIFICATION read; reason and error recorded | not run | failed: still Established at 601.9 s | failed 2 of 2: ended at 91.3 s, NOTIFICATION 6/8. The first run reported only that no full queue was seen (the metric is newer than that daemon); an early end is now reported first |

On `main` the stalled peer's queue backs up only once its socket buffer is
full, at 100 large routes every 10 s; the close at 550.6 s fits a last write
about 70 s after reading stopped. The harness cannot see that write, so it
bounds the close between 480 s, less one KEEPALIVE interval, after reading
stopped and 510 s after the queue was first seen full. Each verdict is
also a pure function (`src/soak/runner/outbound.rs`), with unit tests that
reject each of these failures and a close too early or too late.

**The batch hook makes its own full queue** (#609, 2026-12-23). It used to send
the batch to peers that were all reading and to fail if no queue happened to
fill, which depended on how fast they read: 3 of 12 `--reproduce` runs failed on
a correct daemon. Now one peer stops reading first. On the same daemon (release
build, x86_64 Linux, shared host) 15 of 15 runs passed; a copy that drops what is
pending when a queue is full failed 2 of 2 (1036 and 1038 routes missing); and with
`burst_max_rounds = 0`, so that nothing fills the queue, the run ended `NOT MET`.

Full `smoke` runs, seed 236, same host (functional, not a baseline):

| Daemon | Verdict | Elapsed | What failed |
|---|---|---|---|
| `main` at `5e34e4f` | PASS | 777 s | nothing: 25 of 25 checks, the six required hooks |
| `main` at `4c20663`, before #379 | FAIL | 286 s | `slow-peer-held-others-unaffected`, `slow-peer-recovers`, `no-unexpected-session-reset`, `downstream-no-missing-routes`, `withdraw-latency-bounded`, and the four #281 hooks, each with NOTIFICATION 6/8 |
| `main` at `642c6ae` (with #383), harness capping the idle hold (below) | PASS | 773 s | nothing: 25 of 25 checks, the seven required hooks. Load average 13 to 24 (other test suites running) |
| `main` at `642c6ae`, without that cap | FAIL, aborted at 188 s | 188 s | `faulty-source` refused past the 30 s deadline after repeated header errors: the #383 damping, not the stalled-peer checks |
| `642c6ae` dropping pending work | FAIL; stopped by hand at 4367 s | 4367 s | `slow-peer-recovers` at its first exercise (100 missing, 85 stale, session up), `slow-peer-held-others-unaffected`, and the convergence checks of every later step, since the slow peer stays stale. A negative control now runs with `--fail-fast`, which ends at the first failure |

`readiness-endpoints` and `task-metrics` are not required: they would pass with
the #235 supervision wrong, as long as `/readyz` answered and a task series
existed.

### Not yet required

None of these passes silently: each is reported as `XFAIL` (failed as expected),
`SKIPPED` (not exercised, with the reason), `NOT MET` (exercised, but the state
it is for was never reached), `XPASS` or `FAIL`.

| Hook | Waits on | Today | To promote |
|---|---|---|---|
| `readiness-endpoints` | [#235](https://github.com/dbrucknr/ironbgp/issues/235) | `XPASS` since #294, which shows only that `/readyz` answers | assert `/livez` and `/readyz` JSON through each step, including degraded on RPKI loss and non-zero exit on Failed |
| `task-metrics` | #235 | `XPASS` since #294, which shows only that a task series exists | assert no task failure over the run |
| `restart-detection-by-instance-id` | [#237](https://github.com/dbrucknr/ironbgp/issues/237) | `SKIPPED`: the daemon has an instance ID since #295, which the harness does not read; it restarts the daemon and then runs the ordinary reconcile | detect the restart by instance ID, and start a pass again if it changes during one |
| `secure-management-connection` | [#232](https://github.com/dbrucknr/ironbgp/issues/232) | `SKIPPED`: the daemon has mutual TLS since #293; the harness connects over loopback plaintext only | add mutual TLS in `connect_management` and run once with it |
| `rib-fib-divergence` | [#240](https://github.com/dbrucknr/ironbgp/issues/240), Linux | `SKIPPED`: no kernel table is read | in a network namespace with `CAP_NET_ADMIN`, compare the kernel table with the expected set |
| `local-pref-toward-internal-peers` | [#231](https://github.com/dbrucknr/ironbgp/issues/231) | `XFAIL`: no `LOCAL_PREF` unless one was set (RFC 4271 §5.1.5; recorded in `RFC_AUDIT.md`) | require it |

The **fixtures** in [`fixtures/`](fixtures/README.md) preserve each failing
workload (parameters, seed, topology, config, expected, observed, issue and
platform) so that it can be re-run alone with `--reproduce`.

**Overflow not acted on** (fixed by #297, then superseded by PR #379). An
outbound-channel overflow caused by gRPC originations or withdrawals did not
reset the peer until unrelated BGP traffic arrived: the session stayed
Established and the table stayed wrong. Since PR #379 nothing resets a peer for a
full queue; the same hook now requires that the work owed reaches the peer once
it reads again, still with no BGP traffic to prompt the daemon. It still waits
first until the daemon can hold no advertisement back, so that MRAI does not
decide when routes arrive. #281 stays open for part 3, a paced dump walk.

The expected `NEXT_HOP` toward external peers is the daemon's own address, the
RFC 4271 §5.1.3 default, also for originated routes. If
[#280](https://github.com/dbrucknr/ironbgp/issues/280) changes that, change
`workload::expected`.

**Next hops and `fib_table`** (fixed by #304). Next hops used to be resolved
against `fib_table` alone, so with that table holding no route to them nothing
was advertised. They are now resolved against `next_hop_table`, and a daemon with
a `fib_table` of its own does not start without it. The main workload leaves both
at their default; only the fixture sets them. It runs unprivileged, so nothing is
installed and the harness says nothing about the installed routes (#302, #240).

### Promoting an expected failure

Hooks live in one table, [`src/soak/hooks.rs`](src/soak/hooks.rs). A required
hook passes only if the behaviour works; `XFAIL`, `SKIPPED` and `NOT MET` then
fail the run. When the fix for an issue is in the daemon under test:

1. Run its fixture: `soak --reproduce fixtures/<hook>.toml --daemon-bin <daemon>`.
   Exit 3, `NO LONGER FAILS`, is the signal.
2. Run the full workload with it required: `soak --require <issue>`. This is
   what the combined candidate is tested with; no code changes.
3. After the fix is merged, set that hook's `required` flag to `true` in the
   table, in the same change that removes any workaround below. The fixture
   stays: it is now a regression test that must print `PASS`.
4. A hook reported `SKIPPED`, or whose `XPASS` shows only that something
   exists, has nothing to assert yet. Write the assertion first.

**Workarounds that would mask a fix.** Each keeps today's required checks
meaningful and must go when its issue is fixed:

| Workaround | Would mask | When fixed |
|---|---|---|
| The main workload uses few distinct attribute sets | #281 part 3 (the dump still marks the whole table in one pass under the write lock) | give originated routes distinct attributes. The cap of 200 on `burst_routes`, which kept a burst from overflowing the queue, was removed with PR #379, after which an overflow only waits |
| `LOCAL_PREF` missing toward internal peers is tolerated per route, and judged once by the hook | #231 | replace `LocalPrefRule::KnownGap` in `workload.rs` with a required value |
| `connect_retry_time = 2`, `max_idle_hold_time = 2`, `automatic_retry_limit = 0`, and reconnects that retry | the restart timing of PR #383 (#108): a peer refused during its `IdleHoldTimer`, damped up to 60 s when its sessions keep ending within a minute, and left Idle after 10 consecutive refusing Ceases (RFC 4486 §4). The workload resets the same peers every cycle, so with the defaults a reconnect waits longer than any step's deadline | add a run with default timers whose resets are spaced, or whose deadlines allow for damping |
| The harness restarts the daemon itself before the controller replays | #237 instance ID | make the controller detect the restart |

The no-op UPDATE the slow-peer step used to send, standing in for ongoing BGP
traffic so that the daemon acted on an overflow, is gone: it would mask a
regression of #297. Against a daemon without that change other checks fail along
with the hook. On `c47222b` those were `downstream-no-missing-routes`,
`announce-latency-bounded`, `withdraw-latency-bounded`,
`no-unexpected-session-reset` and `slow-peer-cut-off-others-unaffected`, the
check `slow-peer-held-others-unaffected` replaces.

PR #379 bounded the queue differently from the reset these checks were written
for, and they were revised with it: a stalled peer's session must now be kept
until its `SendHoldTime`, and closed then. If
[#280](https://github.com/dbrucknr/ironbgp/issues/280) changes the next hop
sent to external peers, change `workload::expected`.

### (c) Release gate: the uninterrupted soak

**Not run.** This is its own gate: smoke runs and bounded runs do not satisfy
it. It covers PR-6's multi-peer criteria; the origination soak against a router,
[`lab/soak`](../../lab/soak/README.md), is the 24-hour run for the deployment
profile. It is run **by hand on a dedicated machine** (a GitHub-hosted
job ends after [6 hours](https://docs.github.com/en/actions/reference/limits)).

First, what the combined candidate still needs: #281 fixed (its hooks are
required since PR #379; part 3, a paced dump walk, is open), mutual TLS (#232) in one run, the RIB/FIB comparison (#240) in a
network namespace, and real readiness and task-metric assertions (#235). Until
those last exist, their `XPASS` fails a `--strict-xfail` run.

Then the soak:

1. On the candidate commit, with a clean tree, build `--release --locked`.
2. Use a dedicated, otherwise idle Linux host, unprivileged, with no builds or
   other heavy load. A figure measured otherwise is labelled and is not used as
   a baseline.
3. Run `smoke` with three different seeds.
4. Run `--mode long --duration-secs 86400 --strict-xfail`.
5. Run a longer pre-release soak (its length is not yet decided).

Pass criteria, all of them:

- each run completed on its own: one that was stopped, restarted or assembled
  from pieces does not count (the daemon restart the harness performs as its
  last step is part of the workload);
- exit status 0, `verdict` `PASS`, `aborted` null, `dirty` false, and `commit`
  equal to the candidate;
- retained for each run: commit, workload parameters and seed, versions,
  hardware, duration, peak resource use, every assertion result, and the logs;
- every required check `PASS`, none `NOT RUN`;
- no `XFAIL` or `FAIL` hook, and `SKIPPED` only for what the release states in
  writing that it does not support;
- over the 24-hour and longer runs: withdrawals within 10 s, MRAI-eligible
  re-advertisements within 55 s, healthy-peer silence at most 6 s of a 9 s hold
  time, RSS growth at most 128 MiB and peak at most 2 GiB at the `long` sizes,
  descriptor and thread growth at most 4;
- no panic in any daemon log, and every `ERROR` line explained. One is
  expected per run: the Send Hold Timer Expired that RFC 9687 §5 requires when
  `stalled-peer-closed-by-send-hold-timer` stalls a peer for good.

### Not covered

IPv6, Graceful Restart, route refresh, policy changes beyond the one restart
restriction, BGP Roles, route reflection, TCP MD5, RTR disconnect and expiry,
competing paths for one prefix, a controller restart, real link latency or loss,
and Tokio task counts.
