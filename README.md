<p align="center">
  <img src="pathvector.png" alt="Alt Text" width="500">
</p>

---

[![CI](https://github.com/dbrucknr/pathvector/actions/workflows/ci.yml/badge.svg)](https://github.com/dbrucknr/pathvector/actions/workflows/ci.yml)
[![Publish](https://github.com/dbrucknr/pathvector/actions/workflows/publish.yml/badge.svg)](https://github.com/dbrucknr/pathvector/actions/workflows/publish.yml)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange.svg)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![codecov](https://codecov.io/gh/dbrucknr/pathvector/graph/badge.svg)](https://codecov.io/gh/dbrucknr/pathvector)

A BGP implementation in Rust. Usable as a standalone daemon or embedded directly
into an application. It is under active development; see
[PRODUCTION_READINESS.md](PRODUCTION_READINESS.md) before deploying it.

---

## BGP in 90 seconds

*(Skip this if you already know BGP.)*

The internet is not one network — it is tens of thousands of independent networks
stitched together. Each network is called an **Autonomous System (AS)**: a collection of
IP prefixes under common administrative control. Your ISP is an AS. Google is an AS.

**BGP (Border Gateway Protocol)** is how these ASes tell each other what prefixes they
can reach. It is the routing protocol of the public internet and has been since the early
1990s. BGP-4 is defined in [RFC 4271](https://www.rfc-editor.org/rfc/rfc4271).

BGP is a *path vector* protocol — every route advertisement carries the full sequence of
autonomous systems it has passed through. That sequence is the **AS path**. When you
receive a route, the AS path tells you: "to reach this prefix, packets will travel through
AS 65001, then 65002, then 65003." If your own AS number appears in the path, the route
has looped back — you reject it.

**eBGP** (external) is the session between two routers in *different* ASes. This is what
ISPs use to exchange routes.

**iBGP** (internal) is the session between two routers in the *same* AS. Every BGP
router inside a network must have the same view of the external routing table.

The **three-table RIB model** is how a BGP router organises what it knows:

- **Adj-RIB-In** — one table per peer, routes exactly as received, before any filtering
- **Loc-RIB** — the decision table; import policy filters here, best-path picks a winner
- **Adj-RIB-Out** — one table per peer, routes after export policy, ready to advertise

**Import policy** decides which routes from a peer enter Loc-RIB. **Export policy**
decides which Loc-RIB routes get advertised to each peer. pathvector defaults to
*reject-by-default* for eBGP peers (RFC 8212) — you must explicitly accept routes.

---

## Quick start

**Prerequisites:** Rust ≥ 1.88 and `protoc` ≥ 3 (`brew install protobuf` / `apt install protobuf-compiler`).

```toml
# config.toml — minimal eBGP peer config
[daemon]
local_as = 65002
bgp_id   = "10.0.0.2"   # must be a non-loopback address on this machine
# bgp_port = 1179       # on Linux without CAP_NET_BIND_SERVICE: the daemon
#                       # does not start if it cannot listen (default 179)

[[peers]]
address        = "10.0.0.1"
remote_as      = 65001
import_default = "accept"   # opt in: accept routes from this peer
export_default = "accept"   # opt in: advertise our routes to this peer
```

```bash
# Build and run the daemon
cargo build --release -p pathvectord
./target/release/pathvectord config.toml

# In another terminal — inspect peers and routes
cargo run -p pathvector -- peer list
cargo run -p pathvector -- route list
cargo run -p pathvector -- dashboard        # live ratatui TUI
```

> **⚠️ Security:** the gRPC management API listens on `127.0.0.1` only, without
> authentication: any local process that can connect can add/remove peers and
> originate/withdraw routes. To reach it from another host, configure mutual TLS
> as described in
> [Securing the management API](pathvectord/README.md#securing-the-management-api).
> See [PRODUCTION_READINESS.md](PRODUCTION_READINESS.md) before any real deployment.

See [pathvectord/README.md](pathvectord/README.md) for the full configuration reference,
gRPC API, and GoBGP/BIRD interop guide.

---

## Performance

Each section names the machine it was measured on. The real-table figures cover
**inbound** processing only: one machine, one workload, kernel route installation
off. The head-to-head below compares pathvectord with BIRD, FRR and GoBGP on the
same kind of workload. [Origination capacity](#origination-capacity-sending-a-full-table)
covers the other direction: originating up to 3M IPv4 or IPv6 routes and sending
them to a peer, which works since
[#379](https://github.com/dbrucknr/pathvector/pull/379),
[#386](https://github.com/dbrucknr/pathvector/pull/386) and
[#411](https://github.com/dbrucknr/pathvector/pull/411). None of these figures
establishes production readiness: there is no deployment-scale soak yet
([#236](https://github.com/dbrucknr/pathvector/issues/236),
[#286](https://github.com/dbrucknr/pathvector/issues/286)) and no run against the
target router software ([#287](https://github.com/dbrucknr/pathvector/issues/287)).
See [PRODUCTION_READINESS.md](PRODUCTION_READINESS.md) for the remaining gates.

### Full-table inbound processing: real internet table

*Before* is `main` at `1873641`. *After* is the result of
[PR #324](https://github.com/dbrucknr/pathvector/pull/324), which reworked route
storage and the inbound path. Setup:

- Intel i9-13900K (32 threads), Linux, release build, `fib_install = false`.
- CPU at its `performance` setting (cpufreq governor and EPP `performance`). The
  *After* figure was re-checked on 2026-12-02: 1.08–1.14 s there, 2.7–3.1 s
  under a balanced profile (issue #357).
- RIPE RIS rrc00 RIB dump of 2026-07-12 16:00 UTC (`bview.20260712.1600.gz`,
  SHA-256 `fccd1adb0aeff2a0b352ceba234c6dc5330eabb08f8bad3cab902474ec8ec0d8`).
- 1,131,289 IPv4 prefixes per peer. IPv6 is not replayed.
- Peers connect over loopback BGP sessions.

**One peer**: `just mrt`, median of 5 runs, a freshly started daemon for each run.
Both builds were measured with the same timer (candidate revision `e625660`).

| | Before | After | |
|---|---|---|---|
| **Processing time** | 2.37 s | **1.11 s** | 2.1× faster |
| Throughput | ~477k prefixes/s | **~1.02M prefixes/s** | |
| **Daemon RSS** | 1.24 GB | **474 MB** | 2.6× less |

**Several peers sending at once**: `loadtest --scenarios converge`, one run per
loader count. These were measured separately from the single-peer runs, with a
different harness, so don't compare the 1-loader row with the table above.

| Loaders | Converge, before | Converge, after | Peak RSS, before | Peak RSS, after | Longest write-lock hold, before → after |
|---|---|---|---|---|---|
| 1 | 2.16 s | **1.33 s** | — | — | — |
| 2 | 5.59 s | **3.17 s** | 2.6 GB | **0.73 GB** | 5.6 s → ≤ 50 ms |
| 4 | 15.7 s | **7.46 s** | 5.7 GB | **1.22 GB** | > 10 s → ≤ 50 ms |
| 8 | 46.1 s | **16.9 s** | 14.5 GB | **2.21 GB** | > 30 s → ≤ 50 ms |

At 8 loaders, daemon CPU time per prefix fell from 6.2 µs to 2.9 µs.

The lock-hold column applies to this scenario only; it is not a bound. A single large
event still holds the write lock for its whole duration. Tearing down a full-table peer
takes about 2.3 s, for example. That work is tracked as PR-1 in
[PRODUCTION_READINESS.md](PRODUCTION_READINESS.md).

#### How we measure

Benchmark figures depend on where the clock starts and stops. Here are the choices
behind the figures above, so you can check them or rerun them:

- **Start: the first UPDATE written.** The replayer builds every UPDATE before it
  starts the clock (about 0.16 s for this table, reported separately), so the time
  spent parsing the dump and encoding messages is not counted.
- **Stop: the daemon has applied the End-of-RIB marker.** Each peer sends the IPv4
  End-of-RIB marker after its table
  ([RFC 4724 §2](https://www.rfc-editor.org/rfc/rfc4724#section-2)). One peer's
  UPDATEs are applied in order, so once the daemon reports the marker processed,
  the whole table before it has been applied. The harness checks for that over the
  management API every few milliseconds, so the stop time is accurate to within
  one polling interval.
- **We don't wait for the route count to settle.** Earlier versions waited until
  the route count stopped changing, which streamed the whole table back on each
  poll. That made the measurement mostly measure itself.
- **A run that loses routes fails.** `pathvector-mrt` predicts which prefixes an RFC-conforming
  receiver must keep out of its Loc-RIB: AS_SET (RFC 9774), BLACKHOLE without
  an agreement (RFC 7999), RFC 7606 treat-as-withdraw, and others; see
  [`expect.rs`](pathvector-mrt/src/expect.rs). It then compares the daemon's
  Loc-RIB against that prediction prefix by prefix and exits non-zero on any
  difference. A faster run that dropped or wrongly kept routes is not
  recorded.
- **Faster, with the same results.** `just equivalence` replays the same multi-peer
  workload into both builds and compares their Loc-RIB and peer counters across five
  phases: initial load, peer down, peer back, half withdrawn, and routes replaced.
  Apart from one intentional fix (RFC 4271 §9.1.2.2 (e) with unknown IGP costs),
  the two builds were identical.
- **Medians.** A single `just mrt` run varied by up to 0.4 s on the same build,
  so single-peer comparisons use the median of five runs. The multi-peer figures
  are one run each. Treat them as approximate.
- **Kernel route installation is off** (`fib_install = false`). Unprivileged, every
  install attempt fails, so leaving it on would measure error handling. Time spent
  programming the kernel is not included.
- **Memory** is the daemon's resident set size, read from the OS. The
  multi-peer figure is the peak during the scenario.
- **Write-lock holds** come from the daemon's own
  `pathvectord_state_lock_hold_seconds` histogram. "≤ 50 ms" means every hold
  fell in the 50 ms bucket. It is an upper bound, not an exact maximum.

#### What these numbers do not show

- **Outbound.** These runs measure taking a table in. Sending one is measured
  separately, with originated routes, under
  [Origination capacity](#origination-capacity-sending-a-full-table).
- **Real networks.** Loopback has no network latency, packet loss or slow peers.
- **Kernel FIB programming**, which is disabled for these runs.
- **Other hardware.** The figures come from one machine, and nobody else has
  reproduced them yet. Reports from other hardware are welcome.
- **Other daemons.** See the [head-to-head](#head-to-head-on-a-real-table--bird-frr-gobgp)
  below for BIRD, FRR and GoBGP on the same kind of workload.

#### Reproducing

```bash
# The exact dump measured above (latest-bview.gz changes every 8 hours):
curl -O https://data.ris.ripe.net/rrc00/2026.07/bview.20260712.1600.gz

just mrt ./bview.20260712.1600.gz 5                  # one peer, median of 5
just loadtest ./bview.20260712.1600.gz \
    --loaders 8 --scenarios converge --probe-interval-ms 0
just equivalence ./bview.20260712.1600.gz main       # same results as main?
```

To compare against a baseline, check it out and run the same commands. Don't
measure anything else on the machine at the same time.

### Origination capacity: sending a full table

A controller originates N routes through the gRPC API (`OriginateRoutes`). The
daemon then sends them over eBGP to one BIRD 3.4.1 receiver on loopback, while
the controller blocks and unblocks single prefixes. The routes are synthetic
and share one set of attributes. Measured on `main` at `3197a95` (after
[#429](https://github.com/dbrucknr/pathvector/pull/429)), i9-13900K with the
CPU at `performance`, 4,096-octet messages. Each figure is the median of 3
interleaved runs.

Block latency runs from the API call to the UPDATE on the wire, read from a
packet capture, not from the daemon. "During a full send" means a change made
while the peer is taking the whole table.

| Family | Routes | Steady RSS | Bytes/route | Originate → End-of-RIB | Block p99, during a full send | Block p99, steady |
|---|---|---|---|---|---|---|
| IPv4 | 1M | 473 MiB | 478 | 2.41 s | 136 ms | 0.53 ms |
| IPv4 | 3M | 1,102 MiB | 379 | 7.54 s | 286 ms | 0.58 ms |
| IPv6 | 1M | 551 MiB | 560 | 2.50 s | 94.5 ms | 0.65 ms |
| IPv6 | 3M | 1,285 MiB | 443 | 7.84 s | 248 ms | 0.57 ms |

- **Provisional targets met in every run:** block p99 ≤ 500 ms during a full
  send (highest 290 ms) and ≤ 100 ms in steady state (highest 0.67 ms).
- **Memory.** Before #429, IPv6 at 3M held 9.5 GiB. IPv4 then held 1.4 GiB.
- **Tail.** A steady-state *unblock* can still take up to about 150 ms; the
  cause is not identified.

These runs are not production evidence:

- loopback, one host;
- a BIRD receiver, not the target router
  ([#287](https://github.com/dbrucknr/pathvector/issues/287));
- runs of about two minutes, not a soak
  ([#236](https://github.com/dbrucknr/pathvector/issues/236),
  [#286](https://github.com/dbrucknr/pathvector/issues/286)).

Full tables, method, run context and caveats:
[`2026-12-04-capacity-ipv4-ipv6.md`](pathvector-stress/results/2026-12-04-capacity-ipv4-ipv6.md).
Earlier runs: [`pathvector-stress/results/`](pathvector-stress/results/README.md).

```bash
just capacity --daemons pathvectord --family ipv6 --scales 1000000,3000000 \
    --receivers 1 --phases advertise,change-during-dump --change-after 100
```

The harness reports memory, times and lock holds itself. The wire latencies
also need a packet capture on loopback during the run; the report describes
how it was taken and joined to the harness's `changes.tsv`.

### Head-to-head on a real table — BIRD, FRR, GoBGP

The same full-table workload against current releases of BIRD (3.4.1), FRR
(10.7.1) and GoBGP (4.12.0): 1, 4 or 8 eBGP peers, each replaying one real
collector peer's table from the RIPE RIS dump, all at once. Medians of 3 runs on
one machine (i9-13900K, CPU at its `performance` setting), with a cool-down
before each run; inbound only, no kernel installation. Method, full results and caveats:
[`pathvector-loadtest/HEADTOHEAD.md`](pathvector-loadtest/HEADTOHEAD.md).

| Peers | | pathvectord | BIRD 3.4.1 | FRR 10.7.1 | GoBGP 4.12.0 |
|---|---|---|---|---|---|
| 1 | converge | **1.15 s** | 1.49 s | 6.50 s | 3.01 s |
| 1 | peak RSS | 473 MiB | **401 MiB** | 1,033 MiB | 989 MiB |
| 4 | converge | 8.09 s | 10.58 s | 17.7 s | **7.94 s** |
| 4 | peak RSS | 1,283 MiB | **843 MiB** | 2,309 MiB | 3,326 MiB |
| 8 | converge | 22.1 s | 35.0 s | 35.5 s | **17.6 s** |
| 8 | peak RSS | 2,260 MiB | **1,444 MiB** | 3,989 MiB | 6,540 MiB |
| 8 | CPU time | **29.4 s** | 45.2 s | 35.6 s | 273 s |

pathvectord converges fastest from one peer, is level with GoBGP at four, and
uses the least CPU throughout, on one event-loop thread; GoBGP is fastest at
eight peers by using about 15 cores; BIRD uses the least memory throughout.
FRR's times are with `bgp input-queue-limit` raised; at its default the input
queue stalls reading for about 28 s per run (36 / 46 / 63 s). Measured with the
CPU at its `performance` setting: under a balanced power profile pathvectord
took 2.81 s for one peer and BIRD 1.41 s (issue #357). Outbound is not
compared here: this harness has not been re-run since full-table sends began to
work (#379, #386, #411). The capacity harness compares sending against GoBGP
([2026-12-02 results](pathvector-stress/results/2026-12-02-capacity-3m.md),
[#411](https://github.com/dbrucknr/pathvector/pull/411)).

```bash
just headtohead ./latest-bview.gz --peers 1,4,8 --runs 3
```

### Head-to-head vs GoBGP — synthetic stress test

Apple M2 Max, release profile.

`just stress` runs both daemons (debug profile) on the same host with identical workloads.
`just stress-release` runs both daemons (optimized profile) on the same host with identical workloads — use this for numbers worth recording.

Routes are injected through each daemon's gRPC API, not over a BGP session, and
every route carries the same attributes. The results say nothing about wire-level
convergence.

**Time to add routes** (lower is better, `just stress-release`):

Each step adds only the routes needed to reach the next table size, so compare
times against the number of routes added, not the table size.

| Table size afterwards | Routes added | pathvectord | GoBGP | Ratio |
|---|---|---|---|---|
| 10k  | 10k  | 0.03 s | 0.05 s | **1.7× faster** |
| 100k | 90k  | 0.16 s | 0.36 s | **2.3× faster** |
| 250k | 150k | 0.27 s | 0.59 s | **2.2× faster** |
| 500k | 250k | 0.46 s | 0.93 s | **2.0× faster** |
| 750k | 250k | 0.42 s | 0.90 s | **2.1× faster** |
| 900k | 150k | 0.27 s | 0.54 s | **2.0× faster** |

**Peak RSS** (lower is better, `just stress-release`):

RSS (resident set size) is the physical RAM the process actually occupies at a given moment.

| Table size | pathvectord | GoBGP | Ratio |
|---|---|---|---|
| 10k  | 15.6 MB  | 51.1 MB  | **3.3× less** |
| 100k | 48.8 MB  | 122.0 MB | **2.5× less** |
| 250k | 144.5 MB | 252.9 MB | **1.7× less** |
| 500k | 279.1 MB | 468.7 MB | **1.7× less** |
| 750k | 313.5 MB | 691.0 MB | **2.2× less** |
| 900k | 334.2 MB | 823.6 MB | **2.5× less** |

Per-route cost at 900k: 0.37 KB (pathvectord) vs 0.91 KB (GoBGP). Because every
synthetic route has identical attributes, this is a best case for attribute
interning; a real table will cost more per route.

The numbers above are from `just stress-release`. To reproduce:

```bash
just stress          # debug build — fast to compile, slower numbers
just stress-release  # optimized build — numbers worth recording
```

### Allocator

`pathvectord` and all criterion bench binaries use [jemalloc](https://github.com/jemalloc/jemalloc)
as the global allocator via [`tikv-jemallocator`](https://crates.io/crates/tikv-jemallocator).

BGP control-plane work is allocation-heavy: every route update clones AS paths, community
vectors, and NLRI structs. jemalloc's thread-local magazine caches and aggressive
memory-return behavior reduce fragmentation compared to the system allocator (glibc malloc
on Linux, libmalloc on macOS), which matters for a long-running daemon processing millions
of route events.

Measured improvement vs system allocator on M2 Max (criterion, release profile):

| Benchmark | System alloc | jemalloc | Delta |
|---|---|---|---|
| `loc_rib_insert/10k` | 610 ns | 459 ns | −25% |
| `loc_rib_insert/100k` | 615 ns | 465 ns | −24% |
| `loc_rib_insert/500k` | 1.94 µs | 1.56 µs | −20% |
| `outbound_pipeline/minimal/1` | 274 ns | 174 ns | −37% |
| `outbound_pipeline/dense/1` | 441 ns | 258 ns | −41% |
| `outbound_pipeline/minimal/10` | 1.35 µs | 917 ns | −32% |
| `outbound_pipeline/dense/10` | 2.61 µs | 1.31 µs | −50% |
| `outbound_pipeline/minimal/50` | 6.70 µs | 4.62 µs | −31% |
| `outbound_pipeline/dense/50` | 13.12 µs | 6.17 µs | −53% |
| `select_best/2` | 158 ns | 97 ns | −39% |
| `select_best/10` | 505 ns | 359 ns | −29% |
| `select_best/100` | 2.66 µs | 2.42 µs | −9% |

The outbound pipeline benefits most because each peer advertisement clones the full
attribute set — more allocations per iteration means more leverage from a faster allocator.
`select_best/100` is the floor case: at 100 candidates the comparison work dominates
and allocator choice matters less.

---

## Crate family

Each layer is a separate crate, so a library user can take only the pieces they need.
None of them is on crates.io yet.

| Crate | Description | Start here if you want to… |
|---|---|---|
| [`pathvector-credentials`](pathvector-credentials) | Validated, redacting secret types (TCP MD5 password) | Handle BGP session secrets safely |
| [`pathvector-types`](pathvector-types) | AS numbers, AS paths, communities, NLRI, path attributes | Understand BGP data structures |
| [`pathvector-policy`](pathvector-policy) | Route policy engine: conditions, actions, term evaluation | Write or test BGP route policies |
| [`pathvector-rib`](pathvector-rib) | Adj-RIB-In, Loc-RIB, Adj-RIB-Out, best-path selection | Understand route decision logic |
| [`pathvector-session`](pathvector-session) | BGP FSM, TCP transport, message codec | Embed BGP session handling in an app |
| [`pathvector-sys`](pathvector-sys) | Linux FIB (rtnetlink) and TCP MD5SIG | Understand kernel integration |
| [`pathvector-bmp`](pathvector-bmp) | BMP monitoring station (RFC 7854) | Monitor a router's routing table passively |
| [`pathvector-client`](pathvector-client) | Typed async Rust client for the gRPC management API | Control the daemon from Rust code |
| [`pathvectord`](pathvectord) | BGP daemon: TOML config, gRPC management API | Run a BGP router |
| [`pathvector`](pathvector) | CLI management tool (`peer`, `route`, `policy`, `dashboard`) | Inspect a running daemon |

Dependency graph (compile-time):

```
pathvector-types
├── pathvector-policy
│   └── pathvector-rib
│       └── pathvectord ──── gRPC (runtime) ──── pathvector-client ──── pathvector (CLI)
└── pathvector-session
    └── pathvectord
pathvector-sys
└── pathvectord

pathvector-credentials
├── pathvector-sys
├── pathvector-client
└── pathvectord
```

---

## Reading guide

| I want to… | Read |
|---|---|
| Run the daemon and configure peers | [pathvectord/README.md](pathvectord/README.md) |
| Use the CLI to inspect peers and routes | [pathvector/README.md](pathvector/README.md) |
| Control the daemon from Rust code | [pathvector-client/README.md](pathvector-client/README.md) |
| Understand BGP session and wire format | [pathvector-session/README.md](pathvector-session/README.md) |
| Understand the three-table RIB and best-path | [pathvector-rib/README.md](pathvector-rib/README.md) |
| Write or test a route policy | [pathvector-policy/README.md](pathvector-policy/README.md) |
| Understand BGP types (ASN, community, NLRI) | [pathvector-types/README.md](pathvector-types/README.md) |
| Understand Linux FIB / TCP MD5 integration | [pathvector-sys/README.md](pathvector-sys/README.md) |
| Benchmark with a real internet table | [pathvector-mrt/README.md](pathvector-mrt/README.md) |
| Contribute code | [CONTRIBUTING.md](CONTRIBUTING.md) |
| Understand the test strategy | [TESTING.md](TESTING.md) |
| Assess production deployment readiness | [PRODUCTION_READINESS.md](PRODUCTION_READINESS.md) |
| Describe a route-origination (blackhole) deployment and its failure policy | [ROUTE_ORIGINATION_PROFILE.md](ROUTE_ORIGINATION_PROFILE.md) |
| Pilot a route-origination deployment and roll it back | [PILOT_RUNBOOK.md](PILOT_RUNBOOK.md) |
| Review known gaps and planned work | [TODO.md](TODO.md) |
| Find a command, or get back up to speed | The maintainer handbook in [docs/](docs/src/README.md): `mdbook serve docs` |

---

## Docker

```bash
docker pull ghcr.io/dbrucknr/pathvector:latest
```

To peer pathvectord with GoBGP in Docker, save this as `Dockerfile.gobgp`:

```dockerfile
FROM alpine

RUN wget -q https://github.com/osrg/gobgp/releases/download/v4.12.0/gobgp_4.12.0_linux_amd64.tar.gz \
    && tar xf gobgp_4.12.0_linux_amd64.tar.gz \
    && rm gobgp_4.12.0_linux_amd64.tar.gz

EXPOSE 179 50051

CMD ["./gobgpd", "--log-level=info", "--config-file=/gobgp.conf"]
```

> This Dockerfile hardcodes `linux_amd64`. On Apple Silicon, Docker Desktop
> runs Linux/amd64 under emulation by default, so this works — but it will be
> slower than a native arm64 build.

Then a `docker-compose.yml` that wires them together:

```yaml
services:
  pathvectord:
    image: ghcr.io/dbrucknr/pathvector:latest
    volumes:
      - ./config.toml:/etc/pathvectord/config.toml:ro
    command: ["/etc/pathvectord/config.toml"]
    ports:
      - "127.0.0.1:51200:51200"   # gRPC management API, host loopback only
    cap_add:
      - NET_ADMIN       # required for kernel route installation (RTPROT_BGP)
    networks:
      bgp:
        ipv4_address: 172.30.0.11
    depends_on:
      - gobgp

  gobgp:
    build:
      context: .
      dockerfile: Dockerfile.gobgp
    volumes:
      - ./gobgp.conf:/gobgp.conf:ro
    networks:
      bgp:
        ipv4_address: 172.30.0.10

# Fixed addresses, because both configurations name their peer by IP address:
# pathvectord does not resolve host names, and exits with "invalid IP address
# syntax" if given one.
networks:
  bgp:
    driver: bridge
    ipam:
      config:
        - subnet: 172.30.0.0/24
```

With a minimal `gobgp.conf`:

```toml
[global.config]
  as        = 65001
  router-id = "1.0.0.1"

[[neighbors]]
  [neighbors.config]
    neighbor-address = "172.30.0.11"   # pathvectord's fixed address
    peer-as          = 65002
  [neighbors.transport.config]
    passive-mode = true
```

And `config.toml` for pathvectord pointing at the GoBGP container:

```toml
[daemon]
local_as  = 65002
bgp_id    = "10.0.0.2"
grpc_port = 51200
# Needed for the published port: the default is loopback inside the container.
# Unauthenticated, so for a throwaway lab only; otherwise use mutual TLS
# (pathvectord/README.md, "Securing the management API").
management = { address = "0.0.0.0", allow_insecure = true }

[[peers]]
address        = "172.30.0.10"   # GoBGP's fixed address; an IP address, not a host name
remote_as      = 65001
import_default = "accept"
export_default = "accept"
```

> `NET_ADMIN` is only needed for FIB (kernel routing table) updates. Omit it if
> you are using pathvectord purely as a route collector or policy engine.

---

## Testing

The test suite combines seven layers: unit tests, compiled documentation examples,
property-based tests (proptest), fuzz targets on the codec decode path, ratatui snapshot
tests for the TUI dashboard, Docker-based end-to-end tests against a real GoBGP peer,
and dependency-inversion tests that exercise every CLI subcommand through
`MockDaemonClient` without a live daemon.

```bash
just ci          # unit + property + doc tests, clippy, fmt, MSRV — no Docker required
just e2e         # Docker-based end-to-end suite against a real GoBGP peer
just lint-linux  # run clippy inside a Linux container (catches macOS blind spots)
```

See [TESTING.md](TESTING.md) for the full description of each layer.

---

## Use cases

**Full BGP daemon** — run `pathvectord` on a Linux server and peer with upstream
providers or route reflectors.

**Embedded BGP speaker** — link `pathvector-session` and `pathvector-types` directly
into an application. Useful for load balancers advertising VIPs, or Kubernetes nodes
announcing pod CIDRs.

**BGP monitoring** — embed `pathvector-bmp` as a standalone BMP collector to
receive and inspect route updates from existing routers without participating in routing.

**Policy testing** — use `pathvector-policy` in isolation to validate and unit-test BGP
route policies before deploying them to production.

---

## Ecosystem

pathvector builds on two standalone foundation crates:

- [`ipnetx`](https://crates.io/crates/ipnetx) — set algebra on IP address space (union, intersection, difference)
- [`routemap`](https://crates.io/crates/routemap) — in-memory longest-prefix-match table via stride-4 treebitmap

Both are independently published and have no dependency on pathvector.

---

## Status

Active development. Crates are not yet published to crates.io.

| Crate | Status | Notes |
|---|---|---|
| `pathvector-types` | Stable | Newtypes, AS path, communities, NLRI, all path attributes |
| `pathvector-policy` | Stable | Prefix-list, community, AS-path, local-pref, MED conditions and actions |
| `pathvector-rib` | Stable | Full three-table RIB; best-path steps 2–7, 9–10; LPM forwarding queries |
| `pathvector-session` | Stable | Full BGP FSM; all five message types; 4-byte ASN; GoBGP-validated |
| `pathvector-client` | Stable | Typed async Rust client wrapping all gRPC services |
| `pathvectord` | Active | Full BGP speaker; gRPC management API; dynamic peer add/remove; GoBGP-validated |
| `pathvector` | Active | CLI: peer/route/policy/origination subcommands; live ratatui dashboard |
| `pathvector-bmp` | Active | BMP monitoring station: all 7 message types; per-peer Adj-RIB-In/-Out and Loc-RIB views; GoBGP-validated |

---

## License

MIT — see [LICENSE](LICENSE).
