# ironbgp-stress

Synthetic load harness for ironbgpd.  No Docker required — spawns daemons
as local subprocesses and drives route injection through each daemon's native
gRPC API.

## What it measures

**Stage 1 — ironbgpd only**

| Metric | How |
|---|---|
| Time to add routes | Wall clock from first `originate_routes` call to last batch returning |
| Peak RSS | `ps -p <pid> -o rss=` sampled every 500 ms |
| Final RSS | RSS snapshot after origination completes |
| Error / warn count | ironbgpd stderr lines containing `ERROR` / `WARN` |

Six escalating phases: 10k → 100k → 250k → 500k → 750k → 900k prefixes. The table
accumulates, and each phase's time covers only the routes that phase adds.

**Withdrawal phase** — withdraws every originated route and reports how much RSS is
reclaimed.  Normal allocator page-retention means only ~7% is returned to the
OS immediately; this is expected and not a leak.

**Churn phase** — announces and withdraws the same 10k prefixes 5 times.  RSS
should be flat across cycles; any growth indicates a memory leak.

**Stage 1b — GoBGP 1:1 comparison**

Runs the same phases against GoBGP 4.x using `AddPathStream` (GoBGP's
client-streaming batch RPC), then prints a side-by-side table of time to
add routes and peak RSS.

---

## Prerequisites

### Always required

- Rust (stable, MSRV 1.86+)
- `protoc` on `PATH` — the build script compiles GoBGP v4 proto files

  macOS: `brew install protobuf`

### GoBGP comparison only

- GoBGP 4.x installed — the harness looks for `gobgpd` in `$GOPATH/bin` then
  falls back to `PATH`

  ```
  go install github.com/osrg/gobgp/v4/cmd/gobgpd@latest
  ```

  Verify: `gobgpd --version` should print `gobgpd version 4.x.x`.

---

## Running

### Quick start (ironbgpd phases only, dev build)

```
just stress
```

This builds `ironbgpd` and `stress` in debug mode and runs all phases.
Debug builds are slower; use the release variant for numbers worth recording.

### Release build — recommended for benchmark results

```
cargo build --release -p ironbgpd -p ironbgp-stress
./target/release/stress
```

Or via just:

```
just stress-release
```

### GoBGP comparison

The GoBGP comparison runs automatically as the final section of `just stress`
(or `./target/release/stress`).  If `gobgpd` is not found the harness exits
with a clear error message rather than silently skipping the comparison.

To skip the GoBGP comparison and run only the ironbgpd phases, comment out
the `gobgp_bench::run(...)` call in `src/main.rs` (no flag exists yet — this
is intentional; the comparison is the main point of the harness).

---

## Ports used

| Port | Daemon | Notes |
|---|---|---|
| 59372 | ironbgpd gRPC | Chosen to avoid Docker Desktop's range and the standard 51200 |
| 59373 | gobgpd gRPC | One above ironbgpd; `--api-hosts :59373` flag |
| 11179 | ironbgpd BGP | Non-privileged alternative to 179 |

If a run crashes without killing its child processes, orphans can hold these
ports.  Clean them up with:

```bash
lsof -ti :59372 :59373 | xargs kill -9
```

---

## Interpreting results

### Time to add routes

Time from the first batch call to the last batch returning.  Both daemons use
their native gRPC batch APIs (`originate_routes` / `AddPathStream`) so the
comparison is API-to-API, not wire-BGP-to-wire-BGP.  The numbers reflect RIB
insertion throughput plus gRPC serialisation overhead.

### Peak RSS

Sampled by `ps` every 500 ms.  On macOS, this matches Activity Monitor
(resident set size).  The harness seeds `fetch_max` with the pre-phase RSS so
peak is always ≥ baseline.

### Ratio column

`Ratio (ironbgpd/gobgp) < 1.0` means ironbgpd is faster.  `> 1.0` means GoBGP is
faster.

---

## `capacity`: origination capacity with receiving peers

A second binary, `capacity`, sizes a daemon used as a large route-origination
speaker. It originates N IPv4 (or, with `--family ipv6`, IPv6) prefixes
through each daemon's API
(ironbgpd `OriginateRoutes`, GoBGP `AddPathStream`), almost all of them
/32 host routes and one in 32 a /24, every one with the same attributes, and
advertises them over eBGP to one or two BIRD receivers. Each verdict is read
from the receivers' own tables (`birdc show protocols all`), never from the
daemon under test.

Linux and Docker only. It needs the `h2h-bird:3.4.1` and `h2h-gobgp:4.12.0`
images built for `headtohead` (see `tools/ironbgp-loadtest/HEADTOHEAD.md`).

| Phase | Measures |
|---|---|
| originate | API wall time until the daemon's own table holds N (GoBGP answers `AddPathStream` before applying it); RSS, peak (`VmHWM`), CPU |
| advertise | receivers start; Established until each holds exactly N; UPDATEs sent and NLRI per UPDATE (daemon counters) |
| change-during-dump | ironbgpd only: every receiver drops its session and takes a fresh dump, `--change-dumps` times; during each, single-route block (`OriginateRoute`) and unblock (`WithdrawOriginatedRoute`) pairs on /32s from 100.64.0.0/10; per change, API latency and visibility latency at each receiver, p50/p99/max, mid-dump and after-dump reported apart |
| burst | on the full table, announce then withdraw K extra prefixes; time until every receiver holds N+K, then N |
| reset | receiver 0 restarts its session; time from the new session to N; receiver 1 must keep its session, its N routes and see no withdrawal |
| replay | ironbgpd only: SIGTERM, restart with `replay_timeout`, stream the set back, `CompleteReplay`; time from process start to every receiver holding N, and the lowest count each receiver showed |

A receiver that does not reach its exact count by `--timeout-secs`, a session
that drops when it should not, or `MemAvailable` falling below
`--min-available-gib` (the harness then kills the daemon) fails the run, with
the same criteria for both daemons. The verdicts are judged from the time each
reading was taken, not when the harness inspects it: a first full reading
whose `birdc` call returned after the deadline fails, even if it was launched
before it. A receiver that is full must keep its count
and its session until every receiver is full, and a reset may only pass if the
other receiver was read successfully throughout, with no gap over 1 s; a
failed or missing reading is not evidence that nothing changed. After a
reset or restart, the routes count only once the new session has sent them
again, measured against BIRD's update counter as read before the reset or
restart. A memory-guard trip or a daemon exit fails the run even when
it happens after the last wait. These rules
are pure functions with fixed-time unit tests (`cargo test -p
ironbgp-stress`). `--expect-extra 1` is a negative control:
every run must then fail at the deadline. `--sessions-first` brings the
receivers up on an empty table so routes go out as they are originated
instead of in a table dump. `--extended-messages` makes the receivers offer
RFC 8654 Extended Messages.

`--family ipv6` (ironbgpd only) originates IPv6 routes instead, carried
in `MP_REACH_NLRI` (RFC 4760) over the same IPv4 sessions. Of every 32
prefixes, 24 are /128s (`2a00::/16`, each in its own /64), 7 are /64s
(`2b00::/16`) and one is a /48 (`2c00::/16`). Change prefixes are /128s
from `fd64::/16`. The routes are originated with the daemon as next hop and
sent its `local_ipv6`, so the host needs no IPv6 route; the receivers resolve
it through a static `::/0`.

```bash
just capacity --scales 1000000,3000000 --runs 2
just capacity --receivers 1 --extended-messages --daemons ironbgpd
```

Results go to `target/capacity/results.md`; each run's directory holds the
generated configs, daemon and BIRD logs, every receiver reading
(`receiver-r<i>.tsv`), and `run.txt` naming the daemon, address family,
scale and run. Receivers are polled every 200 ms through
`docker exec`, so times under about 0.3 s are at the resolution of the poll.
The report starts with a `Run context:` line (commit, CPU, RAM, kernel, OS,
Docker, image tags, address family) so runs on different commits or hosts can
be compared. The settings line, the metrics and raw rows, and the CSV fields
also name the family.

### Changes during a dump

`change-during-dump` measures what a blocking controller sees while a peer
takes the full table. Each dump is fresh: every receiver disables its BGP
protocol on a second BIRD CLI socket (bind-mounted from a short temporary
directory), waits until it is down and empty, and re-enables it. Once every
receiver's CLI shows its session Established, a block/unblock pair starts every `--change-interval-ms` (default 20), at most
`--change-concurrency` (16) in flight and `--change-max` (1000) per dump, until
`ironbgpd_bgp_initial_export_seconds` shows End-of-RIB sent to every
receiver; `--change-after` (10) pairs follow as an after-dump control. A pair
blocks a /32 from 100.64.0.0/10 with `OriginateRoute` (the attributes of the
base set), waits until every receiver shows it, unblocks it with
`WithdrawOriginatedRoute`, and waits until every receiver shows it gone.

Visibility is read from BIRD, not the daemon: one long-lived connection per
receiver to its CLI socket polls each prefix in flight with `show route
<p>/32` (tens of microseconds per query), 1 ms between rounds. A change's
visibility latency runs from the call's start to the return of the first
reading that shows it; its resolution, reported as "worst resolution", is
the span from the later of the call and the last reading that did not show
it. A change is mid-dump if some receiver's CLI showed its session
Established in a reading that returned before the call, and a daemon
`/metrics` scrape (every 5 ms) launched after the call shows End-of-RIB not
yet sent to that receiver (with two receivers the dumps need not overlap); after-dump if a scrape that returned before it shows every End-of-RIB
sent; otherwise boundary. A change under way while a receiver had no session is
classed `outage` whatever the dump was doing (see [Sessions](#sessions)). The daemon's metrics only classify changes, never
decide a verdict. A scrape can stall while the daemon is busy with the dump
(about 0.25 s at 220k routes on the #379 build), which delays the end of the
cadence but not the classification. The
report pools every run's changes per daemon and scale and gives p50, p99 and
max (nearest rank) per class; every call is in the run directory's
`changes.tsv`, and the scrapes in `dump-probes.tsv`.

The phase fails if a change is not seen within `--timeout-secs`, is seen
before its call, a session drops or is replaced (per the 200 ms receiver
readings), a receiver is not back at exactly N afterwards, or no change landed
mid-dump. `--change-ghost` is its negative control: the first block is never
sent but still awaited, so every run must fail at the deadline.

### Sessions

The 200 ms readings can miss a session that came and went between two of them,
and never say why one ended. BIRD's own log does: the receivers log every
session event with its time (`debug { states, events }`), and the harness reads
each session's start, end and cause from there: the NOTIFICATION received, the
TCP close, BIRD's own error, or a command on its CLI.

- A session that ends while the harness was doing nothing to end it
  (advertise, each dump once its receivers are re-enabled, burst, the far side
  of a reset or a Graceful Restart expiry, watch-during-changes) fails the run.
  The failure gives the phase, the time into it, the cause, and how long until
  the next session.
- A change made or still unseen during such an outage is reported as `outage`,
  apart from the latency classes: it waited for a session, not for the daemon's
  queues.
- A log that can't be read, or that shows no session at all, fails the run too.

`--change-reset` is the negative control: receiver 0 restarts its session during
the first dump without the checks being told, so the run must fail and name it.

### State lock

For ironbgpd the report also gives, per run, the
`ironbgpd_state_lock_hold_seconds` and `ironbgpd_state_lock_wait_seconds`
histograms per lock kind over two windows, each the difference of two
`/metrics` scrapes so origination is left out: `advertise` (just before the
receivers start until every receiver is full) and `change-during-dump` (every
session down until every receiver is full again, summed over the dumps,
controls excluded). p50, p99 and max are the bucket upper bounds holding that
rank, so they are only as fine as the daemon's buckets.

Recorded runs, with their full context, are in [`results/`](results/README.md):
one report per run and a [`capacity.csv`](results/capacity.csv) to compare
them. The first, [2026-12-02](results/2026-12-02-capacity-3m.md), covers
100k–4M routes and found the table-dump overflow in #281.

## `limits`: the ceiling and bursts

`limits` looks for where ironbgpd gives out as the table grows, and checks that
bursts of changes leave the right routes behind. The method and its limits:
[How we test ironbgp under load](../../docs/src/performance/load-tests.md).
Linux only, no Docker. It writes `target/limits/results.md`.

| Command | What it does |
|---|---|
| `limits climb` | Takes one table size after another (`--steps`, then on by `--beyond` until something gives) through: load, replace, withdraw some, lose the session and reload, run into the route limit, withdraw all. Each step has a daemon of its own. Stops at the first that fails and says which component gave out; late urgent blocks fail a step too, but the climb goes on |
| `limits exhaust --memory-cap-mib N` | No route limit, and the daemon alone under a memory cap (a systemd user scope, no swap). Reports what happens when it runs out, or that it did not by `--exhaust-max` routes; what ironbgpd does is not judged. Fails if the run shows neither: the host's memory guard or the receiver stopped it, or ironbgpd ended for another reason |
| `limits bursts` | On a full table, bursts of 1k to 1M routes: announce, withdraw, announce with other attributes, withdraw, announce again, withdraw half, with no pause, on one connection, on several with routes of their own, and on several changing the same routes |
| `limits peers` | Two receivers. Urgent blocks to the first are timed while the second is well, is sent the whole table, or has stopped reading, in `--rounds` rounds at each of `--sizes` |
| `limits controls` | The negative controls, below |

`--readers` sets what the receiver does during a burst:

| Reader | The session |
|---|---|
| `steady`, `slow` (`--slow-rate` octets a second) | must hold |
| `pause-short`: reads and sends nothing for half the Hold Time | must hold |
| `pause-past-hold`: reads nothing for 1.5 Hold Times, but sends KEEPALIVEs | must hold (RFC 4271 §4.4) |
| `silent-past-hold`: neither, for as long | must end once (RFC 4271 §6.5), and the next must bring the last state |
| `pause-past-send-hold`: reads nothing for longer than the Send Hold Time, but sends KEEPALIVEs | must end once (RFC 9687); about 11 minutes, so not in the default list |
| `during-load`: has just reset its session | is sent the whole table meanwhile |

**The receiver** is the harness's own, because BIRD can't be told to read slowly
or to stop. It runs on a thread of its own in the harness process, so that one
clock times a block from the call to its arrival. Its decoder was written from
the RFCs and shares no code with ironbgpd, but it has the same authors: a
misreading of an RFC that both share would not show here. `capacity` and the
interoperability tests, with BIRD, FRR and GoBGP, are the evidence for that.

**The oracle** is the client's record: every request, when it was sent and
answered, and whether it was applied, refused whole, or neither is known. From
it follows the state each route may end in. A route may be as some request left
it, unless another request that was sent after that one's answer was applied
too. With several connections changing the same routes, several states may be
allowed; on one connection, only one is.

| Check | Fails when |
|---|---|
| `requests` | a request got no clear answer |
| `urgent-requests` | an urgent block or unblock failed. One refused with `ABORTED` is sent again, as the API asks, and the time counts as its delay |
| `settled` | the receiver does not hold the last requested state within `--settle-secs` |
| `missing-routes`, `stale-routes`, `wrong-attributes` | it then lacks a route, has one too many, or has one with any attribute that differs |
| `session` | a session ended that the scenario did not end, or one did not end that had to |
| `session-end` | a session that had to end did so for another cause, or not at its timer's time, by ironbgpd's log: a receiver that isn't reading can't tell |
| `limit` | a request past `max_originated_routes_*` is accepted, or one that fits is refused (ADR-093). The route checks then show that a refused request changed nothing |
| `refusals-reported` | the daemon counted other refusals than the client was told of |
| `block-latency` | the p99 of urgent blocks, one every 20 ms, is over 500 ms during a load or burst, or 100 ms at rest, from when each was due to its arrival. Reported, not judged, while the receiver is slow or stopped |
| `memory` | after a burst, RSS is not back within 5 % plus 16 MiB of its level before. Growth smaller than that goes unseen here, and is the soak's to find. A burst that takes the table past a size at which its hash tables double (about 3.67 million routes, for one) fails this once, without a leak: start from a `--base` beyond it to tell the two apart |
| `daemon-log` | ironbgpd logged an error or a panic |
| `second-table` | `peers`: the two receivers do not end with the same routes and attributes |
| `second-session` | `peers`: the second receiver's session ended when the scenario did not end it |
| `second-stuck` | `peers`: the second receiver held the whole table when it was to have stopped reading |

Each has a negative control, run by `limits controls`: a lost route, a stale
one, a wrong attribute, late blocks, memory still in use, a session reset nobody
reported, one that comes in place of the Hold Timer's, a limit that does not
refuse, a refusal not reported, a second receiver whose session ends once more
than the scenario counts, an error in the daemon's log, a receiver that never reads again, and a killed daemon. A control
passes only if the checks named for it fail and no other does. It also runs
`exhaust` to each of its ends, and confirms that a run that shows nothing fails
and says why.

It can't show: what a router does with the routes; loss or delay on a real
link, since the session runs over loopback; or, when a step fails with the
receiver, the client and the machine all idle, more than that ironbgpd is what
is left. IPv4 routes are originated with next hop 192.0.2.1, which must resolve
on the host; a default route is enough, and the first route's arrival is
checked before anything else.

## Baseline results (2026-06-17, Apple M2 Max, release binary)

Historical figures. The handbook's [Performance and comparisons](https://dbrucknr.github.io/ironbgp/performance/index.html) page has later ones,
including much lower ironbgpd memory use.

### Time to add routes

The GoBGP times in this table stop when `AddPathStream` returns, which GoBGP
does before it has applied the paths, and this harness never checks GoBGP's
table; `capacity` waits for the table.

| Phase | ironbgpd | GoBGP 4.5.0 | Ratio (ironbgpd/gobgp) |
|---|---|---|---|
| 10k  | 0.03 s | 0.05 s | 0.48× |
| 100k | 0.21 s | 0.38 s | 0.54× |
| 500k | 0.85 s | 1.62 s | 0.52× |

ironbgpd added routes ~2× faster than GoBGP in all three phases.

### Peak RSS

**This no longer holds: ironbgpd now uses less memory than GoBGP.** The
`capacity` harness (above) measured about 0.56 KB per originated route for
ironbgpd and 0.87–0.92 KB for GoBGP 4.12 at 1–4M routes (Linux, 2026-12). The
table and the explanation below it describe the 2026-06-17 versions only.

| Phase | ironbgpd | GoBGP 4.5.0 |
|---|---|---|
| 10k  | 33.9 MB  | 50.7 MB  |
| 100k | 265.1 MB | 121.3 MB |
| 500k | 1.4 GB   | 451.8 MB |

ironbgpd used ~3× more memory than GoBGP at 500k routes (~2.6 KB/route vs
~0.9 KB/route).  The gap was attributed to per-route attribute cloning rather
than attribute interning — every route stored its own copy of next-hop, local-
pref, and origin even when thousands of routes shared the same values.

---

## Architecture notes

- `src/main.rs` — ironbgpd phases, withdrawal, churn
- `src/gobgp_bench.rs` — GoBGP comparison phase
- `proto/api/` — GoBGP v4 proto files copied from the Go module cache
- `build.rs` — `tonic-prost-build` compiles the proto files; `protoc` required

The GoBGP client is generated at build time from the v4 proto.  If you upgrade
GoBGP, copy the new proto files from `$GOPATH/pkg/mod/github.com/osrg/gobgp/v4@vX.Y.Z/proto/api/`
into `proto/api/` and rebuild.

---

## Platform support

Tested on macOS (M2 Max).  `ps -p <pid> -o rss=` is macOS-specific; on Linux,
the harness would need to read `/proc/<pid>/status` instead.  The RSS sampler
is the only platform-specific piece — all other harness logic is portable.
