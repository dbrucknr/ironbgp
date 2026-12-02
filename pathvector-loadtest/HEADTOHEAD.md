# Head-to-head: pathvectord, BIRD, FRR and GoBGP on a real table

Measured 2026-12-01 with `just headtohead` (`src/bin/headtohead.rs`). One
machine, inbound only: how fast each daemon takes in full tables from 1, 4 and
8 eBGP peers, and what that costs in memory and CPU.

## Findings

- **One to four peers: pathvectord converges fastest.** 1.10 s for one full
  table against BIRD's 1.41 s, GoBGP's 2.93 s and FRR's 6.3 s (35 s at FRR's
  defaults, see below); 8.2 s for four, just ahead of GoBGP (8.4 s) and BIRD
  (9.9 s).
- **Eight peers: GoBGP converges fastest, by using many cores.** 17.0 s against
  pathvectord's 22.7 s and BIRD's 30.1 s, but with 273 s of CPU (about 16
  cores' worth) and 6.5 GB of memory.
- **pathvectord uses the least CPU at every size** — 1.2 s, 12.2 s and 30.8 s
  for 1, 4 and 8 peers, against BIRD's 1.6 / 13.1 / 39.5 s — on a single
  event-loop thread.
- **BIRD 3 uses the least memory at every size**: 374 MiB, 843 MiB and 1.49 GB,
  about 20–35 % less than pathvectord (474 MiB, 1.23 GB, 2.30 GB). FRR and GoBGP
  use two to three times pathvectord's.
- **FRR's default input-queue flow control dominates its time.** FRR reads a
  full table in about 6 s, but with the default `bgp input-queue-limit` of
  10,000 messages it stops reading a peer while the queue is full and, in every
  run here, resumed only about 28 s after the queue had drained. With the limit
  raised, the same build converges in 6.3 s. Both are reported.

The comparison covers taking routes in. It does not measure advertising them:
pathvectord cannot yet send a full table to a peer (issue #281), so outbound is
not compared.

## Results

Medians of 3 runs (range in brackets). "Converge" is from the first UPDATE
written until a poll of the daemon's own table shows every peer's sentinel
route. Memory is the BGP process's peak resident set (`VmHWM`); CPU is its user
plus system time during the run.

| Peers | Daemon | Converge | Peak RSS | CPU |
|---|---|---|---|---|
| 1 | **pathvectord** | **1.10 s** (1.09–1.12) | 474 MiB | **1.2 s** |
| 1 | BIRD 3.4.1 | 1.41 s (1.39–1.48) | **374 MiB** | 1.6 s |
| 1 | FRR 10.7.1, input-queue-limit 1000000 | 6.29 s (6.25–6.34) | 1,039 MiB | 6.5 s |
| 1 | FRR 10.7.1, defaults | 35.0 s (34.9–35.1) | 1,036 MiB | 7.1 s |
| 1 | GoBGP 4.12.0 | 2.93 s (2.81–3.00) | 978 MiB | 20.1 s |
| 4 | **pathvectord** | **8.22 s** (8.06–8.51) | 1,231 MiB | **12.2 s** |
| 4 | BIRD 3.4.1 | 9.90 s (9.73–10.24) | **843 MiB** | 13.1 s |
| 4 | FRR 10.7.1, input-queue-limit 1000000 | 18.5 s (18.4–18.7) | 2,336 MiB | 18.6 s |
| 4 | FRR 10.7.1, defaults | 45.7 s (44.1–45.7) | 2,331 MiB | 21.6 s |
| 4 | GoBGP 4.12.0 | 8.37 s (8.37–8.37) | 3,304 MiB | 124.7 s |
| 8 | pathvectord | 22.7 s (22.4–23.8) | 2,295 MiB | **30.8 s** |
| 8 | BIRD 3.4.1 | 30.1 s (29.4–31.1) | **1,494 MiB** | 39.5 s |
| 8 | FRR 10.7.1, input-queue-limit 1000000 | 36.1 s (35.9–36.3) | 4,025 MiB | 36.2 s |
| 8 | FRR 10.7.1, defaults | 60.6 s (60.3–60.7) | 4,021 MiB | 42.9 s |
| 8 | **GoBGP 4.12.0** | **17.0 s** (16.0–17.5) | 6,547 MiB | 273.0 s |

FRR's zebra peaked at 8 MiB in every run (BGP routes are not passed to it,
see below) and is not included.

### Prefixes and best routes

Peers send 1,131,289, 4,398,810 and 8,699,623 prefixes in total for 1, 4 and 8
peers. The daemons do not keep identical tables, because they apply different
RFC rules to the same input:

| | Best routes, 1 peer | AS_SET routes (208) | BLACKHOLE without agreement (88) |
|---|---|---|---|
| pathvectord | 1,130,994 | withdrawn (RFC 9774 §3) | not accepted (RFC 7999 §3.3) |
| BIRD 3.4.1 | 1,131,082 | withdrawn | accepted |
| FRR 10.7.1 | 1,131,082 | withdrawn | accepted |
| GoBGP 4.12.0 | 1,131,290 | accepted | accepted |

Each count includes one sentinel per peer. The differences are under 0.03 % of
the table and do not affect the timings materially.

## Method

**Input.** RIPE RIS rrc00 `latest-bview.gz` of 2026-07-12 16:00 UTC (SHA-256
prefix `fccd1adb0aeff2a0`), 1,131,289 IPv4 prefixes. Peer `i` replays the
`i`-th RIB entry of every prefix that has one — a different collector peer's
view each, so best-path selection sees real differences in AS path, ORIGIN,
MED and next hop. The UPDATEs are built once, before any daemon starts, and the
same bytes go to every daemon.

**Peers.** The simulated peers of `pathvector-loadtest`, one TCP session each
from 127.0.0.2, 127.0.0.3, … (AS 65101, 65102, …), all writing at once, each
followed by End-of-RIB and a sentinel route `198.18.<i>.1/32` (RFC 2544
benchmarking space, not in the table). Each daemon applies one peer's UPDATEs in
order, so once every sentinel is in its table, it has taken in every route.

**Completion.** Polled every 100 ms with one exact lookup per sentinel —
`birdc show route <p>`, `vtysh -c 'show bgp ipv4 unicast <p>'`,
`gobgp global rib <p>`, and pathvectord's `GetBestRoute` over gRPC — so the
poll itself does not walk the table. The first version of this harness used
table-walking queries (`where` filters, `longer-prefixes`), which slowed BIRD
by about 0.8 s and added about 150 MiB to its peak at one peer; those numbers
were discarded. Resolution is the poll interval plus a `docker exec`, roughly
0.1–0.2 s.

**Configuration**, matched as far as each daemon allows (the generated configs
are in `target/headtohead/<daemon>/` after a run):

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
`pathvectord`), so the container adds nothing to them. pathvectord is this
repository at `c32b23f` (release build, jemalloc).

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
  across threads (GoBGP used up to ~16 cores here). On a machine with fewer
  cores, GoBGP's lead at eight peers would shrink.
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

Results are printed and written to `target/headtohead/results.md`.
