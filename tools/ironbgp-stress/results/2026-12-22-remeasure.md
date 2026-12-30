# 2026-12-22: re-measurement of the published figures on `main` at `5c71cc0`

The published capacity and head-to-head figures are from the
[2026-12-11 re-measure](2026-12-11-remeasure.md) at `c6866d0`. Since then
`main` has gained, among others:

- the Adj-RIB-Out and outbound work of ADR-101, including #714's lazy unsent
  index (#706);
- the log queue's back-pressure fixes (#684, #710);
- maximum-prefix limits on AddPeer (#712);
- the non-root container image (#713, ADR-102).

This run repeats the 2026-12-11 scenarios with the same harnesses, settings,
receivers and placement, so that each figure has a like-for-like "before" and
"after":

- the **one-receiver matrix** (`R`): IPv4 and IPv6, 1M and 3M routes, every
  phase, with block latency taken on the wire from a packet capture;
- the **two-receiver matrix** (`A2`): 1M and 3M routes, ironbgpd and GoBGP;
- **2.9M routes** with one receiver and with two (`M29-1r`, `M29-2r`);
- the **inbound head-to-head** against BIRD, FRR and GoBGP, plus a comparison
  of `5c71cc0` with `c6866d0` in a single session.

The rows are in [`capacity.csv`](capacity.csv) with `date` 2026-12-22 and
scenarios `R-main`, `A2`, `M29-1r` and `M29-2r`.

## Headline

"Before" is the 2026-12-11 figure for the same scenario, and "after" is
`5c71cc0`. Each cell is the median [min–max].

| Scenario | Metric | Before (`c6866d0`) | After (`5c71cc0`) |
|---|---|---|---|
| 1 receiver, IPv4, 3M | Steady RSS (after the dump) | 853 MiB | 848 MiB [848–858] |
| 1 receiver, IPv4, 3M | Originate → End-of-RIB | 6.68 s | **6.06 s** [6.05–6.25] |
| 1 receiver, IPv4, 3M | Block p99 during a full send, on the wire | 268 ms | 272 ms [272–277] |
| 1 receiver, IPv4, 1M | Steady RSS | 352 MiB | 352 MiB [352–352] |
| 1 receiver, IPv6, 3M | Steady RSS | 1,080 MiB | 1,089 MiB [1,073–1,095] |
| 1 receiver, IPv6, 3M | Originate → End-of-RIB | 7.07 s | **6.41 s** [6.34–6.44] |
| 1 receiver, IPv6, 3M | Block p99 during a full send | 182 ms | 292 ms [229–330] |
| 1 receiver, IPv6, 1M | Block p99 during a full send | 114 ms | 95.2 ms [90.5–96.5] |
| 2 receivers, IPv4, 3M | Table sent to both | 6.34 s | **4.12 s** [4.02–4.23] |
| 2 receivers, IPv4, 3M | RSS after the dump | 941 MiB | 939 MiB [939–939] |
| 2.9M, 1 receiver | RSS after the dump | 838 MiB | 829 MiB [828–829] |
| 2.9M, 2 receivers | RSS after the dump | 923 MiB | 921 MiB [919–922]; the second receiver costs 92 MiB |
| Inbound, 8 peers, same session | ironbgpd CPU | 31.1 s (`c6866d0`, today) | **28.2 s** [28.1–28.3], 9 % less |
| Inbound, 8 peers, same session | ironbgpd converge | 23.9 s (`c6866d0`, today) | **21.1 s** [21.0–21.2], 12 % less |

- **Both block-latency targets were met in every run.** The highest p99 in
  steady state was 0.84 ms, against a target of 100 ms. The highest p99 during
  a full send was 330 ms, against 500 ms.
- **Memory is unchanged** within a few per cent at every point.
- **Sending is faster.**
  - Originate → End-of-RIB fell by 9 % at 3M routes for both families, and
    re-dumps and resets are shorter too.
  - The two-receiver dump at 3M fell by 35 %, and the two-receiver dump at 2.9M
    by 23 %.
  - This run's host was quiet, while 2026-12-11's was busy, so part of these
    gains belongs to the host (see
    [Caveats](2026-12-22-remeasure.md#caveats)). The unchanged GoBGP shows
    the size of that effect: its 3M two-receiver dump was 15 % faster.
- **Inbound from several peers recovered.** In one session, `5c71cc0` uses
  9 % and 8 % less CPU than `c6866d0` at 8 and 4 peers, and converges 12 % and 10 %
  sooner. One peer is level.
- **No regression in block latency.** The IPv6 3M block p99 during a full
  send read 292 ms, against 182 ms on 2026-12-11. A same-session A/B against
  `c6866d0` puts this down to run-to-run spread: `c6866d0` 292 ms [183–314],
  `5c71cc0` 205 ms [135–289] (see
  [IPv6 A/B](2026-12-22-remeasure.md#ipv6-3m-and-1m-ab-against-c6866d0)).
- **No run failed.** One change in one capture could not be matched to a
  packet, because the capture has a hole at that moment (see
  [Failures](2026-12-22-remeasure.md#failures)).

## Compared with other open-source daemons

This run compared ironbgpd with other open-source BGP daemons in two ways:

- **Taking full tables in** from 1, 4 and 8 peers, against BIRD, FRR and
  GoBGP, with the `headtohead` harness.
- **Originating 3M routes and sending them to two receivers**, against GoBGP,
  with the `capacity` harness. GoBGP is the only other daemon that harness
  drives.

Each figure below is copied from a table in the
[Results](2026-12-22-remeasure.md#results) of this report. Each cell is the
median, with the range of the runs in brackets.

### Taking routes in from 1, 4 and 8 peers

One session of 3 runs per daemon and peer count, ironbgpd at `5c71cc0`.
"Converge" runs from the first UPDATE written until a poll of the daemon's own
table shows every peer's sentinel route, which the peer sends after its table. "Peak RSS" is the BGP process's peak
resident set (`VmHWM`), and "CPU" is its user plus system time during the run.
The lowest figure in each column at each peer count is in bold.

| Peers | Daemon | Converge | Peak RSS | CPU |
|---|---|---|---|---|
| 1 | ironbgpd | **1.14 s** [1.13–1.15] | 411 MiB | **1.2 s** |
| 1 | BIRD 3.4.1 | 1.44 s [1.43–1.45] | **401 MiB** | 1.6 s |
| 1 | FRR 10.7.1, input-queue-limit 1000000 | 6.54 s [6.46–6.60] | 1,033 MiB | 6.6 s |
| 1 | GoBGP 4.12.0 | 3.06 s [3.06–3.09] | 1,011 MiB | 16.2 s |
| 4 | ironbgpd | **7.60 s** [7.58–7.65] | 1,227 MiB | **10.9 s** |
| 4 | BIRD 3.4.1 | 11.92 s [8.82–13.94] | **844 MiB** | 15.4 s |
| 4 | FRR 10.7.1, input-queue-limit 1000000 | 17.06 s [17.03–17.40] | 2,308 MiB | 17.2 s |
| 4 | GoBGP 4.12.0 | 8.00 s [7.99–8.17] | 3,703 MiB | 77.9 s |
| 8 | ironbgpd | 21.26 s [21.15–21.38] | 2,369 MiB | **28.3 s** |
| 8 | BIRD 3.4.1 | 35.04 s [25.21–35.10] | **1,445 MiB** | 45.8 s |
| 8 | FRR 10.7.1, input-queue-limit 1000000 | 33.99 s [33.91–34.10] | 3,989 MiB | 34.1 s |
| 8 | GoBGP 4.12.0 | **18.77 s** [18.42–18.89] | 7,185 MiB | 198.1 s |

### Originating 3M routes and sending them to two receivers

IPv4, two BIRD 3.4.1 receivers, 4,096-octet messages, 2 runs per daemon.
"Table sent to both" runs from the sessions reaching Established until both
receivers hold every route. CPU is the daemon's user plus system time over the
same interval.

| 3,000,000 routes, 2 receivers | ironbgpd `5c71cc0` | GoBGP 4.12.0 |
|---|---|---|
| Table sent to both | **4.12 s** [4.02–4.23] | 19.5 s [19.5–19.5] |
| CPU while sending | **4.39 s** [4.35–4.44] | 63.8 s [59.2–68.5] |
| RSS after sending | **939 MiB** [939–939] | 5,841 MiB [5,662–6,021] |
| Originate through the API, until the daemon holds every route | **3.58 s** [3.58–3.58] | 11.7 s [11.1–12.3] |
| One receiver restarts its session: new Established until it holds every route again | **2.31 s** [2.21–2.41] | 13.3 s [13.3–13.3] |

At 1M routes the table reached both receivers in 1.21 s from ironbgpd and
4.93 s from GoBGP, with 394 MiB and 1,909 MiB resident afterwards.

### What the results show

- **Taking routes in, ironbgpd converges first at one and four peers**: 1.14 s
  and 7.60 s. At four peers GoBGP is close behind, at 8.00 s.
- **GoBGP converges first at eight peers**, in 18.8 s against ironbgpd's
  21.3 s. To do it, it uses 7 times ironbgpd's CPU (198 s against 28.3 s) and
  3 times its memory (7,185 MiB against 2,369 MiB). ironbgpd's event loop
  runs on one core. GoBGP spreads its work over many: on average, more than
  10 of the 16 hardware threads it was given. How its lead changes with fewer
  cores was not measured.
- **ironbgpd uses the least CPU at every peer count**: 1.2 s, 10.9 s and
  28.3 s. BIRD, the next lowest, uses 1.6 s, 15.4 s and 45.8 s.
- **BIRD uses the least memory at every peer count**: 401 MiB, 844 MiB and
  1,445 MiB, against ironbgpd's 411 MiB, 1,227 MiB and 2,369 MiB. At one peer
  the two are within 10 MiB. FRR and GoBGP use more than either at every peer
  count.
- **BIRD's times vary the most from run to run** at four and eight peers:
  8.82–13.94 s and 25.21–35.10 s.
- **FRR, even with its input-queue limit raised, is the slowest at one and
  four peers**, and level with BIRD at eight. Its CPU time roughly equals its
  converge time.
- **Sending a 3M table to two receivers, ironbgpd is 4.7 times as fast as
  GoBGP** (4.12 s against 19.5 s). It holds 15 % of GoBGP's memory afterwards
  (939 MiB against 5,841 MiB) and uses 7 % of its CPU while sending (4.39 s
  against 63.8 s).
- **Outbound has not been compared with BIRD, FRR or any other daemon.** The
  origination comparison covers GoBGP only.

### Method and conditions

- **Daemons.**
  - ironbgpd at `5c71cc0`: release build, jemalloc, rustc 1.99.0, run
    natively.
  - BIRD 3.4.1, image `h2h-bird:3.4.1` (ID `c380ecebff0c`), built from the
    release tarball with default options.
  - FRR 10.7.1, FRR's own image `quay.io/frrouting/frr:10.7.1` (ID
    `e995beaa50fd`).
  - GoBGP 4.12.0, release binary, image `h2h-gobgp:4.12.0` (ID
    `1084d7dabdc2`).
  - The BIRD and GoBGP images were rebuilt on the day from the same
    Dockerfiles as on 2026-12-11. The containers use host networking.
  - Memory and CPU are read from `/proc` for the BGP process itself (`bird`,
    `bgpd`, `gobgpd`, `ironbgpd`), so the container adds nothing to them.
    FRR's zebra is not included; BGP routes are not passed to it.
- **Inbound workload.**
  - The input is the RIPE RIS rrc00 dump used since 2026-12-02 (SHA-256
    prefix `fccd1adb0aeff2a0`).
  - Simulated peer `i` replays the table of the collector peer with the
    `i`-th most IPv4 routes, so best-path selection sees real differences in
    AS path, ORIGIN, MED and next hop. Peers send 1,097,777, 4,337,441 and
    8,632,596 prefixes in total for 1, 4 and 8 peers.
  - Every daemon is passive, imports everything, exports nothing and installs
    no kernel routes. FRR's first-AS check is off and its input-queue limit is
    raised to 1,000,000. Configuration is otherwise at defaults; the details
    are in [HEADTOHEAD.md, Method](../../ironbgp-loadtest/HEADTOHEAD.md#method).
  - FRR ran in its own session of 3 runs, after the other three daemons. FRR at
    its defaults was not re-measured; on 2026-12-02 its read flow control held
    it to 35.6, 45.9 and 63.2 s.
  - The daemons keep slightly different tables, because they apply different
    RFC rules to the same input. The differences are under 0.01 % of the
    table (see
    [Prefixes and best routes](../../ironbgp-loadtest/HEADTOHEAD.md#prefixes-and-best-routes)).
- **Origination workload.**
  - `capacity --scales 1000000,3000000 --runs 2 --receivers 2`.
  - The routes are synthetic: /32s and a few /24s, all with one set of
    attributes. Real tables have many attribute sets and would pack fewer
    prefixes into each UPDATE.
  - Routes are originated through each daemon's gRPC API, 10,000 a call:
    ironbgpd's `OriginateRoutes` and GoBGP's `AddPathStream`.
  - The receivers are BIRD 3.4.1, on the same host.
- **Host.**
  - 13th Gen Intel Core i9-13900K, 32 threads, 125.6 GiB RAM, Linux 7.2.15,
    Docker 29.10.2.
  - CPU governor and EPP at `performance`. Under a balanced profile ironbgpd is
    much slower and BIRD is not (2026-12-02, issue #357).
  - Every measured process, the harness included, was pinned to hardware
    threads 0–15 (the eight P-cores and their hyperthreads), with `taskset` or
    `docker run --cpuset-cpus`.
  - All traffic used loopback on one host, so there is no network delay or
    loss.
- **A quieter host than 2026-12-11.**
  - At the start of every step, the 1-minute load average was 0.8–2.0. On
    2026-12-11 it was 0.6–15.6.
  - GoBGP had not changed, yet its two-receiver 3M dump ran about 15 % faster:
    23.0 s on 2026-12-11, 19.5 s today. BIRD's inbound times moved by a few
    per cent.
  - Compare daemons within one date, not across dates.
- **Short runs.** Each run took minutes. This is not a soak.

## Run context

| | |
|---|---|
| Date | 2026-12-22, 13:43–15:45 local time (the IPv6 A/B ran last) |
| ironbgpd commit | `5c71cc0a4e1b4672f0ef4413f31e04a9e69e05f6` (`main`, after #713). For the inbound comparison, also `c6866d0` (the 2026-12-11 build), rebuilt the same day |
| Harness commit | `capacity` and `headtohead` were built from `5c71cc0`. Since `c6866d0`, `capacity` changed only in how it judges sessions: it reads each session's start, end and cause from BIRD's log (#608, #286), and the shared workload code moved to `src/shared`. Its phases, workloads and timings are unchanged |
| ironbgpd build | Release profile, jemalloc, rustc 1.99.0 (b940084d7 2026-09-28). The binaries were copied aside before the first run |
| BIRD | 3.4.1, image `h2h-bird:3.4.1`, rebuilt on the day from the same Dockerfile (ID `c380ecebff0c`; 2026-12-11 used `7b360ba902fa`) |
| GoBGP | 4.12.0, image `h2h-gobgp:4.12.0`, rebuilt the same way (ID `1084d7dabdc2`; 2026-12-11 used `34e6ed8c7f8b`) |
| FRR | 10.7.1, `quay.io/frrouting/frr:10.7.1` (ID `e995beaa50fd`, unchanged) |
| Packet capture | tcpdump in `nicolaka/netshoot:v0.17` (ID `7c6d613e96cb`), host network, on `lo` |
| CPU | 13th Gen Intel Core i9-13900K, 32 threads. Governor `performance` and EPP `performance`, recorded at the start of every step |
| Placement | The same as 2026-12-11. Every measured process ran on hardware threads 0–15: the harness and ironbgpd with `taskset -c 0-15`, and every container with `docker run --cpuset-cpus=0-15` through a wrapper on `PATH` |
| RAM, kernel, Docker | 125.6 GiB; Linux 7.2.15; Docker 29.10.2 (29.10.1 on 2026-12-11) |
| Transport | Loopback on one host |
| Other load | **Quiet.** At the start of every step, the 1-minute load average was 0.8–2.0, and no other cargo, rustc or nextest process was running. On 2026-12-11 those figures were 0.6–15.6 and 2–18. Every step held the benchmark lock and waited for the load average to fall below 2; three steps waited 30–60 s |

## Method

The commands are those of the [2026-12-11 Method](2026-12-11-remeasure.md#method),
unchanged:

- **`R`**: one run per invocation, interleaved. For each run index, the runs
  go 1M then 3M, and IPv4 then IPv6 at each scale. Each run has a packet
  capture on `lo`, which the 2026-12-04 parser reads. 3 runs per point.
- **`A2`**: `capacity --scales 1000000,3000000 --runs 2 --receivers 2`.
- **`M29-1r`, `M29-2r`**: `capacity --daemons ironbgpd --scales 2900000
  --receivers <1|2> --runs 3 --phases advertise,reset`.
- **Inbound head-to-head**:
  - `headtohead --mrt latest-bview.gz --daemons ironbgpd,bird,gobgp --peers
    1,4,8 --runs 3`, in **one** session (2026-12-11 pooled two);
  - then `--daemons frr --frr-input-queue-limit 1000000` once;
  - the dump is RIS rrc00, SHA-256 prefix `fccd1adb0aeff2a0`, the same one as
    before.
- **Build comparison**: the harness ran ironbgpd alone with `--runs 1` at 1, 4
  and 8 peers, alternating `5c71cc0` and `c6866d0` three times each.

Figures are medians over runs, with `[min–max]`.

## Results

### One receiver, IPv4 and IPv6, 1M and 3M (the 2026-12-04 matrix)

"Re-dump" is the longest of the three re-dumps made during change-during-dump,
measured from the first UPDATE to End-of-RIB. The 2026-12-11 column is that
report's own run directories, recomputed with the same script.


#### IPv4, 1,000,000 routes

| metric | 2026-12-22, main `5c71cc0`, median [min–max] (n=3) | 2026-12-11, main `c6866d0` (n=3) |
|---|---|---|
| load1 start | 1.24 [1.12–1.43] | 3.35 [0.55–6.29] |
| load1 end | 1.14 [0.9–1.14] | 1.93 [1.11–4.34] |
| other cargo/rustc/nextest procs | 0 [0–0] | 6 [2–12] |
| originate s | 1.16 [1.16–1.17] | 1.26 [1.23–1.30] |
| RSS after origination MiB | 307 [307–332] | 336 [307–343] |
| bytes/route after origination | 306 [305–331] | 337 [305–344] |
| Established→End-of-RIB on the wire s | 0.712 [0.696–0.759] | 0.889 [0.863–0.908] |
| originate + Established→End-of-RIB s | 1.88 [1.86–1.92] | 2.15 [2.13–2.16] |
| steady RSS (after the dump) MiB | 352 [352–352] | 352 [352–362] |
| steady bytes/route | 352 [352–353] | 354 [353–364] |
| final RSS (after replay) MiB | 351 [349–352] | 352 [352–355] |
| peak RSS MiB | 351 [349–352] | 352 [352–355] |
| UPDATEs in the first dump | 1,238 [1,236–1,238] | 1,236 [1,236–1,236] |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 2.05 [2.03–2.11] | 2.10 [1.86–2.17] |
| mid-dump changes (n) | 470 [417–493] | 411 [365–442] |
| mid-dump block, wire p50 ms | 36.6 [31.4–41.3] | 27.2 [26.4–35.0] |
| mid-dump block, wire p99 ms | 128 [120–189] | 152 [121–157] |
| mid-dump block+unblock, wire p99 ms | 142 [120–183] | 131 [129–163] |
| mid-dump block+unblock, wire max ms | 151 [136–231] | 184 [149–186] |
| mid-dump API p99 ms | 9.20 [8.20–10.3] | 10.3 [9.00–10.7] |
| steady-state changes (n) | 626 [624–628] | 625 [620–631] |
| steady block, wire p99 ms | 0.57 [0.544–0.594] | 0.53 [0.499–0.659] |
| steady block+unblock, wire p99 ms | 0.656 [0.571–0.811] | 0.611 [0.533–14.3] |
| steady block+unblock, wire max ms | 3.15 [0.723–51.7] | 57.3 [0.715–67.4] |
| changes not seen on the wire | 0 [0–0] | 0 [0–0] |
| advertise lock hold max s (bucket) | 0.002 [0.002–0.003] | 0.003 [0.003–0.003] |
| change-dumps lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.003 [0.003–0.003] |
| change-dumps gRPC wait max s (bucket) | 0.004 [0.003–0.004] | 0.004 [0.004–0.0075] |
| block during teardown, API max ms | 0.614 [0.604–0.708] | 0.595 [0.588–0.601] |
| reset s | 0.804 [0.603–0.804] | 0.805 [0.804–1.01] |
| replay s | 2.09 [2.09–2.10] | 2.11 [2.08–2.29] |

#### IPv4, 3,000,000 routes

| metric | 2026-12-22, main `5c71cc0`, median [min–max] (n=3) | 2026-12-11, main `c6866d0` (n=3) |
|---|---|---|
| load1 start | 0.86 [0.84–1.03] | 3.24 [3.00–6.71] |
| load1 end | 1.22 [1.08–1.36] | 4.70 [3.82–5.70] |
| other cargo/rustc/nextest procs | 0 [0–0] | 6 [6–15] |
| originate s | 3.66 [3.64–3.67] | 3.82 [3.81–4.46] |
| RSS after origination MiB | 772 [767–807] | 817 [803–819] |
| bytes/route after origination | 264 [263–276] | 280 [275–281] |
| Established→End-of-RIB on the wire s | 2.41 [2.40–2.58] | 2.87 [2.85–3.30] |
| originate + Established→End-of-RIB s | 6.06 [6.05–6.25] | 6.68 [6.67–7.76] |
| steady RSS (after the dump) MiB | 848 [848–858] | 853 [849–854] |
| steady bytes/route | 291 [291–294] | 293 [292–293] |
| final RSS (after replay) MiB | 859 [857–867] | 898 [887–913] |
| peak RSS MiB | 859 [857–868] | 911 [903–928] |
| UPDATEs in the first dump | 3,693 [3,693–3,693] | 3,697 [3,693–3,703] |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 11.5 [11.4–11.9] | 12.3 [12.2–12.4] |
| mid-dump changes (n) | 974 [769–1,012] | 1,067 [967–1,130] |
| mid-dump block, wire p50 ms | 79.6 [77.6–84.0] | 83.2 [72.4–85.0] |
| mid-dump block, wire p99 ms | 272 [272–277] | 268 [245–284] |
| mid-dump block+unblock, wire p99 ms | 263 [258–273] | 299 [240–367] |
| mid-dump block+unblock, wire max ms | 358 [323–451] | 446 [324–509] |
| mid-dump API p99 ms | 7.60 [7.30–8.60] | 12.1 [10.1–12.3] |
| steady-state changes (n) | 612 [608–632] | 626 [618–633] |
| steady block, wire p99 ms | 0.585 [0.566–0.588] | 0.656 [0.648–0.697] |
| steady block+unblock, wire p99 ms | 0.651 [0.648–0.663] | 0.741 [0.658–0.748] |
| steady block+unblock, wire max ms | 1.55 [1.10–9.79] | 9.53 [0.85–48.9] |
| changes not seen on the wire | 0 [0–1] | 0 [0–0] |
| advertise lock hold max s (bucket) | 0.002 [0.002–0.003] | 0.003 [0.003–0.003] |
| change-dumps lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.003 [0.003–0.003] |
| change-dumps gRPC wait max s (bucket) | 0.002 [0.002–0.003] | 0.004 [0.003–0.005] |
| block during teardown, API max ms | 0.587 [0.582–0.639] | 0.648 [0.599–0.8] |
| reset s | 2.41 [2.41–2.41] | 3.02 [3.02–3.42] |
| replay s | 6.26 [6.24–6.26] | 7.47 [6.99–7.67] |

#### IPv6, 1,000,000 routes

| metric | 2026-12-22, main `5c71cc0`, median [min–max] (n=3) | 2026-12-11, main `c6866d0` (n=3) |
|---|---|---|
| load1 start | 1.14 [0.9–1.14] | 3.16 [0.92–4.40] |
| load1 end | 0.86 [0.84–1.03] | 4.04 [0.87–7.19] |
| other cargo/rustc/nextest procs | 0 [0–0] | 8 [2–18] |
| originate s | 1.15 [1.13–1.22] | 1.17 [1.14–1.25] |
| RSS after origination MiB | 405 [373–408] | 370 [369–370] |
| bytes/route after origination | 408 [374–411] | 372 [371–372] |
| Established→End-of-RIB on the wire s | 0.859 [0.856–0.862] | 0.962 [0.944–1.15] |
| originate + Established→End-of-RIB s | 2.01 [1.99–2.08] | 2.12 [2.10–2.40] |
| steady RSS (after the dump) MiB | 465 [463–471] | 456 [443–468] |
| steady bytes/route | 471 [469–477] | 462 [448–474] |
| final RSS (after replay) MiB | 465 [463–469] | 463 [453–464] |
| peak RSS MiB | 465 [463–469] | 463 [453–464] |
| UPDATEs in the first dump | 3,728 [3,728–3,728] | 3,728 [3,728–3,728] |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 1.88 [1.83–1.99] | 2.26 [1.98–2.30] |
| mid-dump changes (n) | 440 [424–448] | 502 [456–523] |
| mid-dump block, wire p50 ms | 7.62 [7.13–8.84] | 6.54 [3.59–6.86] |
| mid-dump block, wire p99 ms | 95.2 [90.5–96.5] | 114 [90.0–120] |
| mid-dump block+unblock, wire p99 ms | 93.4 [87.6–95.2] | 105 [82.7–135] |
| mid-dump block+unblock, wire max ms | 108 [105–111] | 136 [108–151] |
| mid-dump API p99 ms | 5.00 [5.00–6.80] | 5.70 [5.50–7.60] |
| steady-state changes (n) | 626 [623–629] | 625 [621–625] |
| steady block, wire p99 ms | 0.685 [0.597–0.72] | 0.665 [0.627–0.691] |
| steady block+unblock, wire p99 ms | 0.779 [0.695–0.84] | 0.659 [0.576–0.696] |
| steady block+unblock, wire max ms | 52.3 [33.8–73.1] | 7.14 [1.12–29.8] |
| changes not seen on the wire | 0 [0–0] | 0 [0–0] |
| advertise lock hold max s (bucket) | 0.003 [0.002–0.003] | 0.003 [0.003–0.003] |
| change-dumps lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.003 [0.003–0.003] |
| change-dumps gRPC wait max s (bucket) | 0.004 [0.002–0.004] | 0.004 [0.004–0.004] |
| block during teardown, API max ms | 0.619 [0.59–0.63] | 0.659 [0.563–0.672] |
| reset s | 0.804 [0.804–0.805] | 1.01 [1.00–1.01] |
| replay s | 2.08 [2.07–2.11] | 2.30 [2.30–2.70] |

#### IPv6, 3,000,000 routes

| metric | 2026-12-22, main `5c71cc0`, median [min–max] (n=3) | 2026-12-11, main `c6866d0` (n=3) |
|---|---|---|
| load1 start | 1.22 [1.08–1.36] | 2.80 [2.06–6.01] |
| load1 end | 1.43 [1.24–1.51] | 2.06 [1.68–2.94] |
| other cargo/rustc/nextest procs | 0 [0–0] | 4 [2–5] |
| originate s | 3.47 [3.43–3.48] | 3.78 [3.50–3.78] |
| RSS after origination MiB | 937 [929–940] | 930 [925–935] |
| bytes/route after origination | 322 [319–323] | 320 [318–321] |
| Established→End-of-RIB on the wire s | 2.95 [2.91–2.96] | 3.29 [3.24–3.45] |
| originate + Established→End-of-RIB s | 6.41 [6.34–6.44] | 7.07 [6.74–7.22] |
| steady RSS (after the dump) MiB | 1,089 [1,073–1,095] | 1,080 [1,074–1,098] |
| steady bytes/route | 375 [369–377] | 372 [370–379] |
| final RSS (after replay) MiB | 1,097 [1,089–1,103] | 1,112 [1,104–1,129] |
| peak RSS MiB | 1,097 [1,093–1,106] | 1,113 [1,109–1,131] |
| UPDATEs in the first dump | 11,172 [11,172–11,172] | 11,172 [11,172–11,172] |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 12.2 [12.1–12.2] | 12.2 [12.1–12.5] |
| mid-dump changes (n) | 1,025 [1,000–1,034] | 1,022 [1,003–1,165] |
| mid-dump block, wire p50 ms | 51.5 [48.9–53.8] | 48.3 [46.0–48.6] |
| mid-dump block, wire p99 ms | 292 [229–330] | 182 [164–235] |
| mid-dump block+unblock, wire p99 ms | 261 [255–264] | 266 [246–269] |
| mid-dump block+unblock, wire max ms | 400 [380–402] | 408 [402–409] |
| mid-dump API p99 ms | 4.20 [3.50–4.30] | 4.40 [4.20–4.90] |
| steady-state changes (n) | 633 [618–638] | 628 [628–634] |
| steady block, wire p99 ms | 0.571 [0.532–0.662] | 0.547 [0.536–0.595] |
| steady block+unblock, wire p99 ms | 0.587 [0.571–0.617] | 0.551 [0.549–0.595] |
| steady block+unblock, wire max ms | 0.952 [0.629–71.3] | 0.818 [0.753–66.5] |
| changes not seen on the wire | 0 [0–0] | 0 [0–0] |
| advertise lock hold max s (bucket) | 0.002 [0.002–0.002] | 0.003 [0.003–0.003] |
| change-dumps lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.003 [0.003–0.003] |
| change-dumps gRPC wait max s (bucket) | 0.002 [0.002–0.002] | 0.002 [0.002–0.002] |
| block during teardown, API max ms | 0.682 [0.676–0.704] | 0.606 [0.582–0.618] |
| reset s | 2.82 [2.81–2.82] | 3.22 [3.02–3.22] |
| replay s | 6.65 [6.65–6.66] | 7.07 [7.05–7.09] |

### Two receivers, IPv4, 1M and 3M (the 2026-12-02 matrix A)

Median [min–max] of 2 runs.

| ironbgpd | 2026-12-11 (`c6866d0`) | 2026-12-22 (`5c71cc0`) |
|---|---|---|
| 1M originate s | 1.37 [1.24–1.50] | 1.18 [1.17–1.18] |
| 1M RSS after origination MiB | 308 [307–309] | 321 [307–335] |
| 1M dump s (Established until both full) | 1.61 [1.61–1.61] | 1.21 [1.21–1.21] |
| 1M RSS after the dump MiB | 392 [392–392] | 394 [390–399] |
| 1M reset s | 1.11 [1.00–1.21] | 0.80 [0.80–0.81] |
| 3M originate s | 4.61 [4.50–4.72] | 3.58 [3.58–3.58] |
| 3M originate CPU s | 3.90 [3.79–4.02] | 2.90 [2.90–2.90] |
| 3M RSS after origination MiB | 815 [805–825] | 768 [763–773] |
| 3M dump s | 6.34 [6.04–6.64] | **4.12** [4.02–4.23] |
| 3M dump CPU s | 6.79 [6.35–7.23] | 4.39 [4.35–4.44] |
| 3M RSS after the dump MiB | 941 [941–941] | 939 [939–939] |
| 3M bytes/route after the dump | 323 [323–323] | 323 [323–323] |
| 3M final peak MiB | 982 [969–995] | 946 [943–949] |
| 3M reset s | 3.22 [3.02–3.42] | 2.31 [2.21–2.41] |
| 3M burst 100k announce / withdraw s | 0.43 / 0.44 | 0.34 / 0.33 |
| 3M replay until both full s | 9.93 [9.62–10.2] | 8.28 [8.27–8.30] |

In the replay phase, both receivers again fell to 0 routes while ironbgpd
restarted; each held fewer than N routes for 8.04 s. This matches 2026-12-02
and 2026-12-11 (#282): the harness stops the daemon, and the receivers don't
keep its routes.

GoBGP in the same scenario. GoBGP itself didn't change, so these rows show
the effect of this run's quieter host:

| GoBGP 4.12.0 | 2026-12-11 | 2026-12-22 |
|---|---|---|
| 1M originate s | 4.85 [4.79–4.91] | 4.20 [4.04–4.35] |
| 1M dump s | 7.64 [7.44–7.84] | 4.93 [4.83–5.03] |
| 1M RSS after the dump MiB | 2,028 [2,027–2,028] | 1,909 [1,902–1,916] |
| 3M originate s | 12.84 [12.79–12.89] | 11.7 [11.1–12.3] |
| 3M dump s | 23.03 [21.52–24.53] | 19.5 [19.5–19.5] |
| 3M dump CPU s | 63.83 [58.23–69.42] | 63.8 [59.2–68.5] |
| 3M RSS after the dump MiB | 5,532 [5,492–5,571] | 5,841 [5,662–6,021] |
| 3M reset s | 16.69 [15.49–17.90] | 13.3 [13.3–13.3] |

At 3M routes, ironbgpd sends the table to two receivers 4.7 times as fast as
GoBGP (4.12 s against 19.5 s), using 15 % of GoBGP's memory (939 MiB against
5,841 MiB) and 7 % of its dump CPU time (4.39 s against 63.8 s).

### 2.9M routes, one and two receivers

Phases: originate, advertise and reset.

| ironbgpd `5c71cc0`, IPv4 2.9M | 1 receiver (n=3) | 2 receivers (n=3) | 2026-12-11, 1 / 2 receivers |
|---|---|---|---|
| originate s | 3.48 [3.44–3.58] | 3.50 [3.48–3.62] | 3.69 / 4.10 |
| originate CPU s | 2.82 [2.78–2.90] | 2.82 [2.82–2.91] | 3.03 / 3.40 |
| RSS after origination MiB | 753 [748–754] | 752 [743–755] | 813 / 807 |
| bytes/route after origination | 267 [265–267] | 266 [263–267] | 288 / 286 |
| dump s (Established until every receiver full) | 2.41 [2.41–2.41] | 4.02 [3.82–4.02] | 2.82 / 5.23 |
| dump CPU s | 2.04 [2.02–2.07] | 4.23 [4.21–4.29] | 2.48 / 5.55 |
| UPDATEs per receiver | 3,563 [3,563–3,563] | 3,563 [3,563–3,563] | 3,564 / 3,568 |
| RSS after the dump MiB | 829 [828–829] | 921 [919–922] | 838 / 923 |
| bytes/route after the dump | 294 [294–294] | 327 [326–327] | 297 / 328 |
| peak after the dump MiB | 833 [829–838] | 921 [920–922] | 852 / 927 |
| reset s | 2.21 [2.21–2.21] | 2.21 [2.21–2.21] | 2.62 / 2.82 |

The second receiver adds 92 MiB (33 bytes a route) and 1.6 s to the dump.

### Inbound head-to-head

One session of 3 runs per daemon and peer count. The 2026-12-11 figures are
the published ones: 6 runs pooled from two sessions on a busier host.

| Peers | Daemon | Converge | Peak RSS | CPU | 2026-12-11 converge / CPU |
|---|---|---|---|---|---|
| 1 | **ironbgpd** `5c71cc0` | **1.14 s** (1.13–1.15) | 411 MiB | **1.2 s** | 1.28 s / 1.4 s |
| 1 | BIRD 3.4.1 | 1.44 s (1.43–1.45) | **401 MiB** | 1.6 s | 1.62 s / 1.9 s |
| 1 | FRR 10.7.1, input-queue-limit 1000000 | 6.54 s (6.46–6.60) | 1,033 MiB | 6.6 s | 6.65 s / 6.9 s |
| 1 | GoBGP 4.12.0 | 3.06 s (3.06–3.09) | 1,011 MiB | 16.2 s | 3.17 s / 17.9 s |
| 4 | **ironbgpd** `5c71cc0` | **7.60 s** (7.58–7.65) | 1,227 MiB | **10.9 s** | 9.16 s / 12.6 s |
| 4 | BIRD 3.4.1 | 11.92 s (8.82–13.94) | **844 MiB** | 15.4 s | 11.36 s / 15.3 s |
| 4 | FRR 10.7.1, input-queue-limit 1000000 | 17.06 s (17.03–17.40) | 2,308 MiB | 17.2 s | 18.3 s / 18.4 s |
| 4 | GoBGP 4.12.0 | 8.00 s (7.99–8.17) | 3,703 MiB | 77.9 s | 8.68 s / 87.2 s |
| 8 | ironbgpd `5c71cc0` | 21.26 s (21.15–21.38) | 2,369 MiB | **28.3 s** | 29.2 s / 36.9 s |
| 8 | BIRD 3.4.1 | 35.04 s (25.21–35.10) | **1,445 MiB** | 45.8 s | 33.2 s / 45.0 s |
| 8 | FRR 10.7.1, input-queue-limit 1000000 | 33.99 s (33.91–34.10) | 3,989 MiB | 34.1 s | 38.5 s / 38.8 s |
| 8 | **GoBGP 4.12.0** | **18.77 s** (18.42–18.89) | 7,185 MiB | 198.1 s | 19.7 s / 213.1 s |

- **ironbgpd now converges first at 1 and 4 peers.** At 4 peers it overtook
  GoBGP: 7.60 s against 8.00 s. On 2026-12-11 it was 9.16 s against 8.68 s.
- **GoBGP still converges first at 8 peers**, 18.8 s against 21.3 s, but it
  spends 7 times the CPU (198 s against 28.3 s) and 3 times the memory to do
  it.
- **No run failed**, and no run found its port still in use.
- **Best-route counts differ between daemons**, as before (see
  [HEADTOHEAD.md](../../ironbgp-loadtest/HEADTOHEAD.md#prefixes-and-best-routes)).
  ironbgpd's, BIRD's and GoBGP's counts match their 2026-12-11 counts exactly.

**ironbgpd against `c6866d0`, same session.** Three runs each, alternating
the two builds:

| Build | 1 peer converge | 4 peers converge | 4 peers CPU | 8 peers converge | 8 peers CPU | 8 peers peak RSS |
|---|---|---|---|---|---|---|
| `c6866d0` (2026-12-11) | 1.14 s [1.07–1.15] | 8.48 s [8.47–8.53] | 11.9 s | 23.94 s [23.89–23.95] | 31.1 s | 2,363 MiB |
| `5c71cc0` (2026-12-22) | 1.14 s [1.12–1.15] | 7.65 s [7.48–7.71] | 10.9 s (−8 %) | 21.12 s [20.95–21.22] | 28.2 s (−9 %) | 2,364 MiB |

On 2026-12-11, `c6866d0` used 36.1 s of CPU at 8 peers. Today it used
31.1 s. Most of the "+23 %" reported then against `a42b6ba` therefore came
from the busy host, and this run's code gains are the 8–12 % in the table
above. `a42b6ba` was not re-run, so today's figures can't be compared with
it directly.

## Failures

No run failed, and none was repeated.

- **One change could not be matched on the wire** (IPv4 3M, run 2, during the
  third re-dump):
  - The change was a block of a /32 at 2.077 s, followed by its unblock
    190 ms later.
  - The capture holds the withdrawal but not the announcement.
  - The parser reports a hole of 65,483 bytes in the capture of that session,
    14 ms after the block. The kernel reported no dropped packets; a 64 KiB
    hole is the size of one unsplit segment, so a large loopback segment that
    the capture missed is a likely cause, though this run doesn't confirm it.
  - The harness's own visibility measure at the receiver saw the block take
    effect after 189 ms and clear after 177 ms. So the route did reach the
    receiver, and the problem is in the capture, not the daemon.
  - The change is excluded from that run's wire latencies, and nothing else is
    affected.
  - No 2026-12-11 capture had a hole.

## What got worse, and what could not be compared

- **IPv6 3M block p99 during a full send read 292 ms [229–330]**, against
  182 ms on 2026-12-11 and 248 ms on 2026-12-04. The A/B below shows this is
  run-to-run spread, not a change in the daemon.
- **IPv6 1M RSS after origination read 405 MiB** [373–408], against 370 MiB
  on 2026-12-11. In the A/B below, both builds measured 373 MiB, so the
  higher readings are spread between runs, not growth.
- **The steady-state block-and-unblock max at IPv6 1M rose from 7.1 to
  52 ms** [34–73]. It is a single worst change per run; its p99 is 0.78 ms. On
  2026-12-04 the max was 30–56 ms at every point, so 2026-12-11's 7.1 ms was
  the low one.
- **Mid-dump block p50 at IPv4 1M rose from 27 to 37 ms**, while the p99 fell
  (152 → 128 ms).
- **Couldn't be separated:** apart from the inbound build comparison, every
  improvement in this report mixes code changes with a quieter host (see
  [Caveats](#caveats)).

### IPv6 3M and 1M A/B against `c6866d0`

This A/B tests whether the IPv6 3M figure above is a regression. It ran in a
single session, using the `R` command, every phase and a capture on `lo`, with
the same placement, lock and memory cap.

- The builds alternated, `5c71cc0` then `c6866d0`: three runs each at 3M, then
  one run each at 1M.
- Each build ran with **its own commit's `capacity`**. Today's harness writes
  `restart_marker` into the daemon config, and `c6866d0` rejects that field
  (it was added later, in #531). A first attempt that gave `c6866d0` today's
  harness failed in all four of its runs at config parsing, before any route
  was originated. Those runs are left out. Its three `5c71cc0` 3M runs, made
  alongside, measured block p99 215 ms [171–241].
- The 1-minute load average at each start was 1.4–1.9.

| IPv6 | `c6866d0` | `5c71cc0` |
|---|---|---|
| 3M mid-dump block, wire p50 ms (n=3) | 44.7 [44.3–48.2] | 45.0 [44.8–50.5] |
| 3M mid-dump block, wire p99 ms | 292 [183–314] | 205 [135–289] |
| 3M mid-dump block+unblock, wire p99 ms | 248 [236–278] | 270 [167–271] |
| 3M mid-dump block+unblock, wire max ms | 385 [379–419] | 398 [360–400] |
| 3M originate s | 3.57 [3.56–3.58] | 3.55 [3.51–3.55] |
| 3M RSS after origination MiB | 932 [925–934] | 929 [924–931] |
| 3M steady RSS MiB | 1,079 [1,079–1,089] | 1,081 [1,068–1,107] |
| 1M RSS after origination MiB (n=1) | 373 | 373 |
| 1M mid-dump block, wire p99 ms (n=1) | 91.7 | 92.6 |

- **The builds are level.** Every median above lies within the other build's
  range.
- **The block p99 swings by 100–150 ms between runs of the same build.**
  `5c71cc0` measured 135–330 ms over its nine 3M runs today, and `c6866d0`
  183–314 ms. Each run has about 1,100 mid-dump changes, so the p99 rests on
  the run's worst dozen or so.
- **This report's 292 ms and 2026-12-11's 182 ms both lie within that
  spread.**
- **Memory after origination is the same for both builds** at 3M and at 1M.
- **Three of these captures had small holes**, of 8–19 KB. Every change was
  still matched on the wire.

## Caveats

- **The host was much quieter than on 2026-12-11.**
  - The unchanged GoBGP and BIRD show the size of that effect. GoBGP's
    two-receiver dump at 1M took 7.64 → 4.93 s, and at 3M 23.0 → 19.5 s.
  - BIRD's inbound runs moved by a few per cent in either direction.
  - Only the inbound build comparison was made within one session.
- **Loopback, one host, BIRD receivers.** These aren't the target router
  software (#287), and there's no network delay.
- **One attribute set, synthetic prefixes, 4,096-octet messages**, as before.
- **Short runs.** Capacity runs took 1 to 7 minutes each, and head-to-head
  sessions up to 20 minutes. This is not a soak.
- **Lock figures are bucket upper bounds.**
- **The head-to-head ran one session, not two.**
- **Not repeated:**
  - 2M and 4M routes;
  - the Extended Messages matrices (`B`, `C1x`);
  - `--sessions-first` (`D`);
  - the threshold search (`E`);
  - the negative controls and the dhat profile of 2026-12-02;
  - the `a42b6ba` and earlier inbound builds.

## Raw data

The run directories are kept outside the repository. They hold the packet
captures, daemon and BIRD logs, `changes.tsv`, `/metrics` scrapes and per-run
load, as well as the scripts that produced the tables.
