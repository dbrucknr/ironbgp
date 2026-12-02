# Head-to-head: pathvectord, BIRD, FRR and GoBGP on a real table

Measured 2026-12-02 with `just headtohead` (`src/bin/headtohead.rs`). One
machine, inbound only: how fast each daemon takes in full tables from 1, 4 and
8 eBGP peers, and what that costs in memory and CPU.

## Findings

- **One peer: BIRD converges fastest.** 1.41 s for one collector peer's full
  table against pathvectord's 2.81 s, GoBGP's 4.05 s and FRR's 6.59 s (34.8 s
  at FRR's defaults, see below), and with the least CPU (1.7 s against
  pathvectord's 3.2 s).
- **Four peers: pathvectord converges fastest.** 8.75 s against GoBGP's 10.0 s
  and BIRD's 11.0 s, with the least CPU (12.6 s against BIRD's 14.8 s).
- **Eight peers: GoBGP, pathvectord and BIRD are close.** GoBGP 29.2 s,
  pathvectord 30.0 s, BIRD 32.5 s (its runs ranged 27.6–40.2 s), FRR 35.1 s.
  GoBGP spends 354 s of CPU (about 12 cores' worth) and 6.4 GB to get there.
  FRR uses the least CPU (35.2 s), then pathvectord (40.5 s) and BIRD (43.7 s).
- **BIRD 3 uses the least memory at every size**: 401 MiB, 844 MiB and 1.45 GB,
  15–36 % less than pathvectord (474 MiB, 1.22 GB, 2.26 GB). FRR and GoBGP use
  1.8 to 2.8 times pathvectord's.
- **FRR's default input-queue flow control dominates its time.** With the
  default `bgp input-queue-limit` of 10,000 messages, FRR stops reading a peer
  while the queue is full and, in every run here, resumed only about 28 s after
  the queue had drained. With the limit raised, the same build converges in
  6.6 / 17.8 / 35.1 s instead of 34.8 / 45.5 / 62.9 s. Both are reported.

The comparison covers taking routes in. It does not measure advertising them:
pathvectord cannot yet send a full table to a peer (issue #281), so outbound is
not compared.

## Results

Medians of 3 runs (range in brackets); every requested run completed, and
every run started with the CPU cooled (see Method). "Converge" is from the
first UPDATE written until a poll of the daemon's own table shows every peer's
sentinel route. Memory is the BGP process's peak resident set (`VmHWM`); CPU is
its user plus system time during the run.

| Peers | Daemon | Converge | Peak RSS | CPU |
|---|---|---|---|---|
| 1 | pathvectord | 2.81 s (2.71–2.83) | 474 MiB | 3.2 s |
| 1 | **BIRD 3.4.1** | **1.41 s** (1.38–1.53) | **401 MiB** | **1.7 s** |
| 1 | FRR 10.7.1, input-queue-limit 1000000 | 6.59 s (6.51–6.65) | 1,033 MiB | 6.8 s |
| 1 | FRR 10.7.1, defaults | 34.8 s (34.2–35.5) | 1,031 MiB | 7.6 s |
| 1 | GoBGP 4.12.0 | 4.05 s (3.80–4.05) | 958 MiB | 23.4 s |
| 4 | **pathvectord** | **8.75 s** (8.21–9.81) | 1,221 MiB | **12.6 s** |
| 4 | BIRD 3.4.1 | 10.98 s (10.89–14.33) | **844 MiB** | 14.8 s |
| 4 | FRR 10.7.1, input-queue-limit 1000000 | 17.8 s (17.6–17.8) | 2,307 MiB | 17.7 s |
| 4 | FRR 10.7.1, defaults | 45.5 s (44.1–45.9) | 2,302 MiB | 21.2 s |
| 4 | GoBGP 4.12.0 | 10.01 s (9.99–10.17) | 3,233 MiB | 127.4 s |
| 8 | pathvectord | 30.0 s (29.5–30.6) | 2,256 MiB | 40.5 s |
| 8 | BIRD 3.4.1 | 32.5 s (27.6–40.2) | **1,445 MiB** | 43.7 s |
| 8 | FRR 10.7.1, input-queue-limit 1000000 | 35.1 s (35.1–35.6) | 3,988 MiB | **35.2 s** |
| 8 | FRR 10.7.1, defaults | 62.9 s (62.2–63.5) | 3,982 MiB | 42.7 s |
| 8 | **GoBGP 4.12.0** | **29.2 s** (29.2–30.2) | 6,386 MiB | 354.3 s |

FRR's zebra peaked at 7–8 MiB in every run (BGP routes are not passed to it,
see below) and is not included.

### Prefixes and best routes

Peers send 1,097,777, 4,337,441 and 8,632,596 prefixes in total for 1, 4 and 8
peers. The daemons do not keep identical tables, because they apply different
RFC rules to the same input. With one peer:

| | Best routes, 1 peer | BLACKHOLE without agreement (4 routes) |
|---|---|---|
| pathvectord | 1,097,774 | not accepted (RFC 7999 §3.3) |
| BIRD 3.4.1 | 1,097,779 | accepted |
| FRR 10.7.1 | 1,097,778 | accepted |
| GoBGP 4.12.0 | 1,097,778 | accepted |

Each count includes one sentinel per peer; BIRD's also includes the host's
default route, which it learns from the kernel to resolve next hops. This
peer's table has no `AS_SET` routes (which pathvectord, BIRD and FRR withdraw,
RFC 9774 §3); other peers' tables have a few. The differences are under
0.01 % of the table and do not affect the timings materially.

## Method

**Input.** RIPE RIS rrc00 `latest-bview.gz` of 2026-07-12 16:00 UTC (SHA-256
prefix `fccd1adb0aeff2a0`), 1,131,289 IPv4 prefixes. Peer `i` replays the
table of the collector peer with the `i`-th most IPv4 routes in the dump: every
RIB entry carrying that peer's Peer Index (RFC 6396 §4.3.4), and nothing for
the prefixes that peer has no route for. Each simulated peer is thus one real
collector peer, and best-path selection sees real differences in AS path,
ORIGIN, MED and next hop. The UPDATEs are built once, before any daemon
starts, and the same bytes go to every daemon.

**Peers.** The simulated peers of `pathvector-loadtest`, one TCP session each
from 127.0.0.2, 127.0.0.3, … (AS 65101, 65102, …), all writing at once, each
followed by End-of-RIB and a sentinel route `198.18.<i>.1/32` (RFC 2544
benchmarking space, not in the table). Each daemon applies one peer's UPDATEs in
order, so once every sentinel is in its table, it has taken in every route.

**Cool-down.** Before every run the harness waits at least 30 s, then until
the CPU package temperature (`x86_pkg_temp`) is within 5 °C of the idle
temperature it read at startup (at most 300 s), so a daemon does not start on
a CPU still hot from the multi-core run before it. Every run here started at
26–31 °C, against an idle 29 °C.

**Completion.** Polled every 100 ms with one exact lookup per sentinel —
`birdc show route <p>`, `vtysh -c 'show bgp ipv4 unicast <p>'`,
`gobgp global rib <p>`, and pathvectord's `GetBestRoute` over gRPC — so the
poll itself does not walk the table. The first version of this harness used
table-walking queries (`where` filters, `longer-prefixes`), which slowed BIRD
by about 0.8 s and added about 150 MiB to its peak at one peer; those numbers
were discarded. Resolution is the poll interval plus a `docker exec`, roughly
0.1–0.2 s.

**Configuration**, matched as far as each daemon allows (the generated configs
are in `target/headtohead/<daemon>-<peers>p-run<n>/` after a run, with each
daemon's log):

- Listen on the host's primary address, port 1179; peers connect to it from
  their loopback addresses, so traffic stays on the host. Not 127.0.0.1: FRR's
  zebra does not track loopback addresses, and bgpd then refuses the session
  ("No path to specified Neighbor").
- Passive sessions, eBGP multihop (BIRD `multihop`, FRR `ebgp-multihop 2`,
  GoBGP `ebgp-multihop`), import everything, export nothing.
- No kernel route installation: pathvectord `fib_install = false`; BIRD has no
  kernel export; FRR `bgp no-rib`; GoBGP does not install routes.
- Next hops resolvable through the host's default route: BIRD learns the
  kernel table (`protocol kernel { learn; ... export none; }`), FRR uses
  `ip nht resolve-via-default`, GoBGP does not check, pathvectord reads the
  kernel table.
- FRR: `no neighbor ... enforce-first-as`. The replayed routes keep the
  AS_PATH the collector recorded, so their first AS is not the simulated
  peer's; FRR's default first-AS check (RFC 4271 §6.3, a MAY) rejected every
  route. The others do not make the check by default.
- FRR runs with `CAP_NET_ADMIN` and `CAP_SYS_ADMIN`, without which its daemons
  do not start. The host's routing tables, rules and forwarding settings were
  compared before and after every session and did not change.
- Everything else at defaults, except FRR's input-queue limit in the rows
  that say so.

**Environment.** Intel Core i9-13900K (32 threads), 125 GiB RAM, Pop!_OS 24.04,
Linux 7.2.15, Docker 29.10.1. BIRD, FRR and GoBGP run in Docker with host
networking; pathvectord runs natively. Memory and CPU are read from
`/proc/<pid>` of the BGP process in each case (`bird`, `bgpd`, `gobgpd`,
`pathvectord`), so the container adds nothing to them. The process is the one
the run started — the spawned pathvectord, or the named process descended from
the run's container — never a same-named process elsewhere on the host. pathvectord is this
repository at `a866c25` (release build, jemalloc).

**Versions.** The current releases on 2026-12-01: BIRD 3.4.1 built from the
release tarball (`headtohead/Dockerfile.bird`, default options), FRR 10.7.1
from FRR's own image `quay.io/frrouting/frr:10.7.1`, GoBGP 4.12.0 release
binary (`pathvector-e2e/Dockerfile` with `GOBGP_VERSION=4.12.0`). The e2e
suite's images are older Debian packages and were not used.

## Caveats

- One machine, one dump, loopback transport. Absolute numbers will differ
  elsewhere; the comparison is the point.
- Inbound only, no kernel installation, no policy beyond accept-all. Daemons
  that are slower to take routes in may be faster at other work (outbound
  dumps, FIB programming, policy).
- pathvectord's event loop runs on one core; BIRD 3 and GoBGP spread work
  across threads (GoBGP averaged about 12 cores at eight peers). On a machine
  with fewer cores, GoBGP's eight-peer time would grow.
- Each peer replays one real collector peer, so the input is what a router
  with that many full-table transit sessions would receive. Results depend on
  it: a mixed sample (each prefix from whichever collector peer the dump lists
  first) took pathvectord 1.1 s at one peer, against 2.8 s for a single real
  peer's table, while BIRD's time barely changed.
- FRR's default result is real out-of-the-box behaviour, but the stall is in
  its read flow control, not its route processing; the tuned rows show the
  latter. Other FRR settings were not explored.
- BIRD 2.x, still widely deployed, was not tested.

## Reproduce

```bash
curl -O https://data.ris.ripe.net/rrc00/latest-bview.gz
just headtohead ./latest-bview.gz --peers 1,4,8 --runs 3
just headtohead ./latest-bview.gz --daemons frr --frr-input-queue-limit 1000000
```

Results are printed and written to `target/headtohead/results.md`. A run that
fails (a daemon that does not start, a send error, no convergence within
`--timeout-secs`) is listed there with its error, the "Runs" column counts
only the successful runs a median covers, and the command exits 1.
