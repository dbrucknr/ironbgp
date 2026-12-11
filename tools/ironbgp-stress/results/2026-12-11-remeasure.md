# 2026-12-11: re-measurement of the published figures on `main` at `c6866d0`

The published capacity and head-to-head figures date from 2026-12-02 to
2026-12-04. Since then `main` gained, among others, the #281 origination-lock
work (#469, #474, #479, #496), WatchRoutes convergence (#505), the store
belief (#504), shared Adj-RIB-Out attribute sets (#507, ADR-084 in
[DECISIONS.md](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-084--an-adj-rib-out-stores-each-prefix-as-its-nlri-and-a-pointer-to-a-shared-attribute-set))
and fuzz fixes (#510). This run repeats the published scenarios with the same
harnesses, settings and receivers, so that each figure has a like-for-like
"before" and "after":

- the **2026-12-04 one-receiver matrix** (`R`): IPv4 and IPv6 at 1M and 3M
  routes, every phase, block latency on the wire from a packet capture;
- the **2026-12-02 two-receiver matrix** (`A`): 1M and 3M routes, ironbgpd and
  GoBGP, default phases;
- **2.9M routes with one and two receivers**, the size ADR-084 was measured
  at (new rows: no earlier capacity row has this size);
- the **inbound head-to-head** against BIRD, FRR and GoBGP
  ([HEADTOHEAD.md](../../ironbgp-loadtest/HEADTOHEAD.md)), and a same-session
  comparison of ironbgpd with the build the 2026-12-02 head-to-head used.

The rows are in [`capacity.csv`](capacity.csv) with `date` 2026-12-11 and
scenarios `R-main`, `A2`, `M29-1r` and `M29-2r`.

## Headline

Before is the latest published figure for the same scenario; after is
`c6866d0`, median [min–max].

| Scenario | Metric | Before | After |
|---|---|---|---|
| 1 receiver, IPv4, 3M | Steady RSS (after the dump) | 1,102 MiB (2026-12-04) | **853 MiB** [849–854] |
| 1 receiver, IPv4, 3M | Originate → End-of-RIB | 7.54 s | **6.68 s** [6.67–7.76] |
| 1 receiver, IPv4, 3M | Block p99 during a full send, on the wire | 286 ms | 268 ms [245–284] |
| 1 receiver, IPv4, 1M | Steady RSS | 473 MiB | **352 MiB** [352–362] |
| 1 receiver, IPv6, 3M | Steady RSS | 1,285 MiB | **1,080 MiB** [1,074–1,098] |
| 1 receiver, IPv6, 3M | Originate → End-of-RIB | 7.84 s | **7.07 s** [6.74–7.22] |
| 1 receiver, IPv6, 1M | Block p99 during a full send | 94.5 ms | 114 ms [90.0–120] |
| 2 receivers, IPv4, 3M | Table sent to both | failed (2026-12-02, #281) | **6.34 s** [6.04–6.64] |
| 2 receivers, IPv4, 3M | RSS after the dump | 2,705 MiB (2026-12-03) | **941 MiB** [941–941] |
| 2.9M, 1 receiver | RSS after the dump | no earlier row | 838 MiB [832–841] |
| 2.9M, 2 receivers | RSS after the dump | no earlier row | 923 MiB [922–927]: the second receiver costs 85 MiB |
| Inbound, 8 peers (same session) | ironbgpd CPU | 29.3 s (`a42b6ba`) | **36.1 s** [32.4–36.3], 23 % more |
| Inbound, 8 peers (same session) | ironbgpd converge | 22.4 s (`a42b6ba`) | 28.4 s [25.1–28.5] |

- **Memory fell everywhere a table is sent**, by 16–26 % with one receiver
  and by two thirds with two (against 2026-12-03, before #429 as well). The
  size of the fall is consistent with #507's shared Adj-RIB-Out attribute
  sets, but this run does not separate it from the other changes. The second
  receiver at 2.9M costs 85 MiB here, against ADR-084's 96 MiB with an FRR
  receiver.
- **Sending is a little faster**: originate → End-of-RIB 10–15 % shorter,
  almost all of it in origination (3M IPv4 4.68 → 3.82 s); the dump itself
  takes as long as before.
- **Both block-latency targets are still met** in every run (p99 ≤ 100 ms in
  steady state, ≤ 500 ms during a full send), but the median latency of a
  block during a full send rose (see [What got worse](2026-12-11-remeasure.md#what-got-worse-and-what-could-not-be-compared)).
- **Taking routes in from several peers got slower**: 23–24 % more CPU at 4
  and 8 peers than the 2026-12-02 build, measured side by side.
- **Three kinds of run failure**, none in a median: one receiver reset its
  session mid-dump (IPv6 3M, cause not identified), four runs lost a fixed
  harness port at start, and two head-to-head runs found the BGP port still
  busy (see [Failures](2026-12-11-remeasure.md#failures)).

## Run context

| | |
|---|---|
| Date | 2026-12-11, 14:59–17:01 local time |
| ironbgpd commit | `c6866d0c73a2ab9b1d8cf4f070095d88f6a9ab84` (`main`, after #510). For the inbound comparison also `a42b6ba` (the 2026-12-02 head-to-head build), `3197a95` and `7e9996d` |
| Harness commit | `capacity` and `headtohead` built from `c6866d0`, unchanged. The `a42b6ba` comparison used that commit's own `headtohead`, which differs from today's only in names |
| ironbgpd build | release profile, jemalloc, rustc 1.99.0 (b940084d7 2026-09-28). The binaries were copied aside before the first run, so no rebuild could change them |
| BIRD | 3.4.1, image `h2h-bird:3.4.1`, rebuilt from the same Dockerfile on the day (ID `7b360ba902fa`; 2026-12-04 used `c03955b37e2b`) |
| GoBGP | 4.12.0, image `h2h-gobgp:4.12.0`, rebuilt the same way (ID `34e6ed8c7f8b`) |
| FRR | 10.7.1, `quay.io/frrouting/frr:10.7.1` (ID `e995beaa50fd`) |
| Packet capture | tcpdump in `nicolaka/netshoot:v0.17` (ID `7c6d613e96cb`), host network, on `lo` |
| CPU | 13th Gen Intel Core i9-13900K, 32 threads; governor `performance`, EPP `performance`, system76-power profile Performance (printed by both harnesses and recorded at the start of every step) |
| Placement | **Every measured process on hardware threads 0–15** (the eight P-cores with their hyperthreads): the harness and ironbgpd with `taskset -c 0-15`, every container with `docker run --cpuset-cpus=0-15` through a wrapper on `PATH`, so the harnesses ran unchanged. The earlier runs were unpinned on all 32 threads. The harness reports "16 threads" for this reason |
| RAM, kernel, OS, Docker | 125.6 GiB; Linux 7.2.15-76070215-generic; Pop!_OS 24.04 LTS; Docker 29.10.1 |
| Transport | loopback on one host |
| Other load | The host was shared with other builds and tests, which ran on threads 16–31. Every step held the lab's benchmark lock, so no two measurements overlapped. Unlike 2026-12-04, runs did **not** wait for the load average to fall below 2, because it rarely did: the 1-minute load average at the start of a step was 0.6–15.6. Per-run values are in the tables |

## Method

The commands and defaults of the reports being repeated; only the placement
above differs.

**One receiver (`R`, the [2026-12-04 method](2026-12-04-capacity-ipv4-ipv6.md#method)).**
One run per invocation, interleaved: for each run index, 1M then 3M, and IPv4
then IPv6 at each. A packet capture on `lo` for each run; block latency and
Established→End-of-RIB are read from it with the 2026-12-04 parser. Per run:

```
./capacity --daemons ironbgpd --family <ipv4|ipv6> \
  --scales <N> --receivers 1 --runs 1 \
  --phases advertise,change-during-dump,reset,burst,replay --change-after 100 \
  --bursts 100000 --burst-reps 2 --burst-scales <N> --replay-scales <N> \
  --timeout-secs 900 --ironbgpd-bin <binary> --work-dir <dir>
```

**Two receivers (`A2`, the [2026-12-02 matrix A](2026-12-02-capacity-3m.md#commands)),**
at 1M and 3M (2M and 4M were not repeated):

```
./capacity --scales 1000000,3000000 --runs 2 --receivers 2 --work-dir <dir>
```

**2.9M routes (`M29-1r`, `M29-2r`)**, the phases of the
[2026-12-03 memory runs](2026-12-03-adj-rib-out-aspath.md#settings):

```
./capacity --daemons ironbgpd --scales 2900000 --receivers <1|2> --runs <n> \
  --phases advertise,reset --work-dir <dir>
```

**Inbound head-to-head.** `headtohead --mrt latest-bview.gz --daemons
ironbgpd,bird,gobgp --peers 1,4,8 --runs 3` in two sessions, pooled (decided
before the second ran), and `--daemons frr --frr-input-queue-limit 1000000`
once. The same RIS rrc00 dump as on 2026-12-02 (SHA-256 prefix
`fccd1adb0aeff2a0`). For the build comparison the harness ran ironbgpd alone
with `--runs 1`, alternating `c6866d0` and `a42b6ba`, three times each; then
`3197a95` and `7e9996d` twice each at 4 and 8 peers.

Figures are medians over runs, with `[min–max]`, copied from the harness
output or, for wire figures, from the parser.

## Results

### One receiver, IPv4 and IPv6, 1M and 3M (the 2026-12-04 matrix)

Each cell is the median [min–max] over runs; the 2026-12-04 column is that
report's `main`, recomputed from its run directories with the same script.
"Re-dump" is the longest of the three change-during-dump re-dumps, from the
first UPDATE to End-of-RIB. The 3M points include make-up runs, which ran
after the interleaved ones (see Failures).

#### IPv4, 1,000,000 routes

| metric | 2026-12-11, main `c6866d0`, median [min–max] (n=3) | 2026-12-04, main `3197a95` (n=3) |
|---|---|---|
| load1 start | 3.35 [0.55–6.29] | 1.50 [1.21–1.86] |
| load1 end | 1.93 [1.11–4.34] | 1.12 [0.91–1.41] |
| other cargo/rustc/nextest processes at start and end | 6 [2–12] | 0 [0–0] |
| originate s | 1.26 [1.23–1.30] | 1.55 [1.55–1.55] |
| RSS after origination MiB | 336 [307–343] | 293 [292–295] |
| bytes/route after origination | 337 [305–344] | 289 [288–292] |
| Established→End-of-RIB on the wire s | 0.889 [0.863–0.908] | 0.859 [0.851–0.873] |
| originate + Established→End-of-RIB s | 2.15 [2.13–2.16] | 2.41 [2.40–2.42] |
| steady RSS (after the dump) MiB | 352 [352–362] | 473 [473–475] |
| steady bytes/route | 354 [353–364] | 478 [478–480] |
| final RSS (after replay) MiB | 352 [352–355] | 474 [472–478] |
| peak RSS MiB | 352 [352–355] | 474 [472–478] |
| UPDATEs in the first dump | 1,236 [1,236–1,236] | 1,539 [1,509–1,548] |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 2.10 [1.86–2.17] | 2.28 [1.86–2.30] |
| mid-dump changes (n) | 411 [365–442] | 410 [404–464] |
| mid-dump block, wire p50 ms | 27.2 [26.4–35.0] | 17.2 [9.26–18.5] |
| mid-dump block, wire p99 ms | 152 [121–157] | 136 [106–161] |
| mid-dump block+unblock, wire p99 ms | 131 [129–163] | 134 [106–164] |
| mid-dump block+unblock, wire max ms | 184 [149–186] | 167 [144–196] |
| mid-dump API p99 ms | 10.3 [9.00–10.7] | 7.10 [6.50–7.40] |
| steady-state changes (n) | 625 [620–631] | 627 [617–630] |
| steady block, wire p99 ms | 0.53 [0.499–0.659] | 0.532 [0.52–0.584] |
| steady block+unblock, wire p99 ms | 0.611 [0.533–14.3] | 0.655 [0.603–30.6] |
| steady block+unblock, wire max ms | 57.3 [0.715–67.4] | 56.5 [42.4–154] |
| changes not seen on the wire | 0 [0–0] | 0 [0–0] |
| advertise lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.004 [0.004–0.004] |
| change-dumps lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.003 [0.003–0.004] |
| change-dumps gRPC wait max s (bucket) | 0.004 [0.004–0.0075] | 0.004 [0.004–0.005] |
| block during teardown, API max ms | 0.595 [0.588–0.601] | 21.2 [21.1–22.9] |
| reset s | 0.805 [0.804–1.01] | 1.00 [0.805–1.01] |
| replay s | 2.11 [2.08–2.29] | 2.50 [2.49–2.52] |

#### IPv4, 3,000,000 routes

| metric | 2026-12-11, main `c6866d0`, median [min–max] (n=3) | 2026-12-04, main `3197a95` (n=3) |
|---|---|---|
| load1 start | 3.24 [3.00–6.71] | 0.9 [0.73–1.08] |
| load1 end | 4.70 [3.82–5.70] | 1.35 [1.30–1.39] |
| other cargo/rustc/nextest processes at start and end | 6 [6–15] | 0 [0–0] |
| originate s | 3.82 [3.81–4.46] | 4.68 [4.68–4.69] |
| RSS after origination MiB | 817 [803–819] | 749 [742–753] |
| bytes/route after origination | 280 [275–281] | 256 [253–257] |
| Established→End-of-RIB on the wire s | 2.87 [2.85–3.30] | 2.86 [2.84–2.91] |
| originate + Established→End-of-RIB s | 6.68 [6.67–7.76] | 7.54 [7.51–7.60] |
| steady RSS (after the dump) MiB | 853 [849–854] | 1,102 [1,100–1,104] |
| steady bytes/route | 293 [292–293] | 379 [379–380] |
| final RSS (after replay) MiB | 898 [887–913] | 1,104 [1,102–1,107] |
| peak RSS MiB | 911 [903–928] | 1,104 [1,102–1,107] |
| UPDATEs in the first dump | 3,697 [3,693–3,703] | 4,666 [4,541–4,698] |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 12.3 [12.2–12.4] | 12.0 [12.0–12.4] |
| mid-dump changes (n) | 1,067 [967–1,130] | 990 [875–1,025] |
| mid-dump block, wire p50 ms | 83.2 [72.4–85.0] | 66.6 [65.8–67.8] |
| mid-dump block, wire p99 ms | 268 [245–284] | 286 [277–290] |
| mid-dump block+unblock, wire p99 ms | 299 [240–367] | 263 [246–277] |
| mid-dump block+unblock, wire max ms | 446 [324–509] | 355 [328–417] |
| mid-dump API p99 ms | 12.1 [10.1–12.3] | 8.10 [4.90–8.30] |
| steady-state changes (n) | 626 [618–633] | 628 [620–634] |
| steady block, wire p99 ms | 0.656 [0.648–0.697] | 0.584 [0.583–0.597] |
| steady block+unblock, wire p99 ms | 0.741 [0.658–0.748] | 0.652 [0.63–0.656] |
| steady block+unblock, wire max ms | 9.53 [0.85–48.9] | 90.2 [0.719–109] |
| changes not seen on the wire | 0 [0–0] | 0 [0–0] |
| advertise lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.005 [0.004–0.005] |
| change-dumps lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.004 [0.004–0.004] |
| change-dumps gRPC wait max s (bucket) | 0.004 [0.003–0.005] | 0.003 [0.003–0.004] |
| block during teardown, API max ms | 0.648 [0.599–0.8] | 56.1 [54.4–57.3] |
| reset s | 3.02 [3.02–3.42] | 2.82 [2.81–2.82] |
| replay s | 7.47 [6.99–7.67] | 7.88 [7.86–7.89] |

#### IPv6, 1,000,000 routes

| metric | 2026-12-11, main `c6866d0`, median [min–max] (n=3) | 2026-12-04, main `3197a95` (n=3) |
|---|---|---|
| load1 start | 3.16 [0.92–4.40] | 1.12 [0.91–1.18] |
| load1 end | 4.04 [0.87–7.19] | 1.08 [0.73–1.11] |
| other cargo/rustc/nextest processes at start and end | 8 [2–18] | 0 [0–0] |
| originate s | 1.17 [1.14–1.25] | 1.55 [1.54–1.56] |
| RSS after origination MiB | 370 [369–370] | 356 [354–356] |
| bytes/route after origination | 372 [371–372] | 356 [354–356] |
| Established→End-of-RIB on the wire s | 0.962 [0.944–1.15] | 0.953 [0.939–0.979] |
| originate + Established→End-of-RIB s | 2.12 [2.10–2.40] | 2.50 [2.49–2.53] |
| steady RSS (after the dump) MiB | 456 [443–468] | 551 [551–554] |
| steady bytes/route | 462 [448–474] | 560 [560–563] |
| final RSS (after replay) MiB | 463 [453–464] | 555 [550–561] |
| peak RSS MiB | 463 [453–464] | 555 [550–561] |
| UPDATEs in the first dump | 3,728 [3,728–3,728] | 4,680 [4,641–4,746] |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 2.26 [1.98–2.30] | 1.96 [1.96–2.04] |
| mid-dump changes (n) | 502 [456–523] | 451 [446–456] |
| mid-dump block, wire p50 ms | 6.54 [3.59–6.86] | 3.87 [3.81–4.02] |
| mid-dump block, wire p99 ms | 114 [90.0–120] | 94.5 [88.0–97.3] |
| mid-dump block+unblock, wire p99 ms | 105 [82.7–135] | 87.1 [85.2–94.5] |
| mid-dump block+unblock, wire max ms | 136 [108–151] | 104 [104–112] |
| mid-dump API p99 ms | 5.70 [5.50–7.60] | 5.60 [5.20–5.80] |
| steady-state changes (n) | 625 [621–625] | 628 [622–629] |
| steady block, wire p99 ms | 0.665 [0.627–0.691] | 0.654 [0.603–0.667] |
| steady block+unblock, wire p99 ms | 0.659 [0.576–0.696] | 0.667 [0.572–0.68] |
| steady block+unblock, wire max ms | 7.14 [1.12–29.8] | 20.6 [3.90–29.2] |
| changes not seen on the wire | 0 [0–0] | 0 [0–0] |
| advertise lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.004 [0.003–0.004] |
| change-dumps lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.004 [0.003–0.004] |
| change-dumps gRPC wait max s (bucket) | 0.004 [0.004–0.004] | 0.005 [0.004–0.005] |
| block during teardown, API max ms | 0.659 [0.563–0.672] | 21.2 [21.1–22.6] |
| reset s | 1.01 [1.00–1.01] | 1.01 [1.00–1.01] |
| replay s | 2.30 [2.30–2.70] | 2.70 [2.67–2.71] |

#### IPv6, 3,000,000 routes

| metric | 2026-12-11, main `c6866d0`, median [min–max] (n=3) | 2026-12-04, main `3197a95` (n=3) |
|---|---|---|
| load1 start | 2.80 [2.06–6.01] | 1.35 [1.30–1.56] |
| load1 end | 2.06 [1.68–2.94] | 1.49 [1.32–1.50] |
| other cargo/rustc/nextest processes at start and end | 4 [2–5] | 0 [0–0] |
| originate s | 3.78 [3.50–3.78] | 4.60 [4.59–4.63] |
| RSS after origination MiB | 930 [925–935] | 897 [897–898] |
| bytes/route after origination | 320 [318–321] | 308 [308–308] |
| Established→End-of-RIB on the wire s | 3.29 [3.24–3.45] | 3.24 [3.23–3.26] |
| originate + Established→End-of-RIB s | 7.07 [6.74–7.22] | 7.84 [7.83–7.87] |
| steady RSS (after the dump) MiB | 1,080 [1,074–1,098] | 1,285 [1,284–1,285] |
| steady bytes/route | 372 [370–379] | 443 [443–443] |
| final RSS (after replay) MiB | 1,112 [1,104–1,129] | 1,287 [1,285–1,290] |
| peak RSS MiB | 1,113 [1,109–1,131] | 1,287 [1,285–1,290] |
| UPDATEs in the first dump | 11,172 [11,172–11,172] | 14,117 [13,501–14,237] |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 12.2 [12.1–12.5] | 11.7 [11.7–11.8] |
| mid-dump changes (n) | 1,022 [1,003–1,165] | 1,080 [1,055–1,102] |
| mid-dump block, wire p50 ms | 48.3 [46.0–48.6] | 39.0 [38.8–43.0] |
| mid-dump block, wire p99 ms | 182 [164–235] | 248 [226–248] |
| mid-dump block+unblock, wire p99 ms | 266 [246–269] | 235 [226–258] |
| mid-dump block+unblock, wire max ms | 408 [402–409] | 387 [374–431] |
| mid-dump API p99 ms | 4.40 [4.20–4.90] | 5.00 [4.60–5.20] |
| steady-state changes (n) | 628 [628–634] | 624 [616–627] |
| steady block, wire p99 ms | 0.547 [0.536–0.595] | 0.57 [0.564–0.653] |
| steady block+unblock, wire p99 ms | 0.551 [0.549–0.595] | 0.597 [0.59–0.653] |
| steady block+unblock, wire max ms | 0.818 [0.753–66.5] | 48.2 [6.25–81.7] |
| changes not seen on the wire | 0 [0–0] | 0 [0–0] |
| advertise lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.005 [0.004–0.005] |
| change-dumps lock hold max s (bucket) | 0.003 [0.003–0.003] | 0.005 [0.004–0.005] |
| change-dumps gRPC wait max s (bucket) | 0.002 [0.002–0.002] | 0.003 [0.003–0.005] |
| block during teardown, API max ms | 0.606 [0.582–0.618] | 56.5 [55.8–57.2] |
| reset s | 3.22 [3.02–3.22] | 3.02 [3.02–3.22] |
| replay s | 7.07 [7.05–7.09] | 8.03 [8.02–8.04] |

**Targets** (provisional): block p99 ≤ 100 ms in steady state, ≤ 500 ms
during a full send. Met in every run. The highest steady-state per-run p99,
block or unblock, was 14.3 ms (IPv4 1M); the highest p99 during a full send
was 367 ms (block and unblock, IPv4 3M). The slowest single change took
509 ms (IPv4 3M, during a full send), above the p99 target's value for one
change but not a p99.

**Capture.** tcpdump dropped no packets. The parser found one gap in each of
two IPv6 3M runs (4 and 5); every change was matched on the wire.

### Two receivers, IPv4, 1M and 3M (the 2026-12-02 matrix A)

Median [min–max] of 2 runs, as on 2026-12-02. That run's ironbgpd could not
send a full table (#281), so its dump columns are empty; the 2026-12-03 memory
run (`mem-branch-2r`, `5ce03ff`, 3M, advertise and reset only) is the latest
two-receiver ironbgpd figure that did send one.

| ironbgpd | 2026-12-02 (`fc1e4bd`) | 2026-12-03 (`5ce03ff`) | 2026-12-11 (`c6866d0`) |
|---|---|---|---|
| 1M originate s | 1.30 | — | 1.37 [1.24–1.50] |
| 1M RSS after origination MiB | 577 | — | 308 [307–309] |
| 1M dump s (Established until both full) | failed | — | 1.61 [1.61–1.61] |
| 1M RSS after the dump MiB | — | — | 392 [392–392] |
| 1M reset s | — | — | 1.11 [1.00–1.21] |
| 3M originate s | 3.93 | 4.72 | 4.61 [4.50–4.72] |
| 3M originate CPU s | 3.23 | 3.80 | 3.90 [3.79–4.02] |
| 3M RSS after origination MiB | 1,628 | 1,627 | 815 [805–825] |
| 3M dump s | failed | 10.96 | 6.34 [6.04–6.64] |
| 3M dump CPU s | — | 10.96 | 6.79 [6.35–7.23] |
| 3M RSS after the dump MiB | — | 2,705 | 941 [941–941] |
| 3M bytes/route after the dump | — | — | 323 [323–323] |
| 3M final peak MiB | 3,386 | 2,761 | 982 [969–995] |
| 3M reset s | — | 5.63 | 3.22 [3.02–3.42] |
| 3M burst 100k announce / withdraw s | — | — | 0.43 / 0.44 |
| 3M replay until both full s | — | — | 9.93 [9.62–10.2] |

In the replay phase both receivers fell to 0 routes while ironbgpd restarted
(each held fewer than N for 9.75 s), as on 2026-12-02 (#282): the harness
stops the daemon, and the receivers do not keep its routes.

GoBGP, the same scenario. GoBGP did not change; these rows show the effect of
this run's placement and load:

| GoBGP 4.12.0 | 2026-12-02 | 2026-12-11 |
|---|---|---|
| 1M originate s | 4.01 | 4.85 [4.79–4.91] |
| 1M dump s | 5.43 | 7.64 [7.44–7.84] |
| 1M RSS after the dump MiB | 2,001 | 2,028 [2,027–2,028] |
| 3M originate s | 12.29 | 12.84 [12.79–12.89] |
| 3M dump s | 20.11 | 23.03 [21.52–24.53] |
| 3M dump CPU s | 73.09 | 63.83 [58.23–69.42] |
| 3M RSS after the dump MiB | 5,620 | 5,532 [5,492–5,571] |
| 3M reset s | 12.98 | 16.69 [15.49–17.90] |

At 3M ironbgpd sends the table to two receivers 3.6 times as fast as GoBGP
(6.34 s against 23.0 s), with a sixth of the memory (941 against 5,532 MiB).

### 2.9M routes, one and two receivers

Phases originate, advertise and reset. No earlier capacity row has this size;
ADR-084 measured it with an FRR receiver (#506): steady RSS with one peer
1,126 → 834 MiB, a second peer 380 → 96 MiB.

| ironbgpd `c6866d0`, IPv4 2.9M | 1 receiver (n=3) | 2 receivers (n=3) |
|---|---|---|
| originate s | 3.69 [3.64–4.13] | 4.10 [3.63–4.21] |
| originate CPU s | 3.03 [2.98–3.45] | 3.40 [2.96–3.50] |
| RSS after origination MiB | 813 [779–852] | 807 [786–826] |
| bytes/route after origination | 288 [276–302] | 286 [279–293] |
| dump s (Established until every receiver full) | 2.82 [2.81–3.22] | 5.23 [5.03–6.03] |
| dump CPU s | 2.48 [2.48–2.93] | 5.55 [5.42–6.26] |
| UPDATEs per receiver | 3,564 [3,563–3,574] | 3,568 [3,565–3,573] |
| RSS after the dump MiB | 838 [832–841] | 923 [922–927] |
| bytes/route after the dump | 297 [295–298] | 328 [328–330] |
| peak after the dump MiB | 852 [846–872] | 927 [923–930] |
| reset s | 2.62 [2.41–3.02] | 2.82 [2.61–3.02] |

The second receiver adds 85 MiB (31 bytes a route) and 2.4 s to the dump,
which goes to both receivers at once.

### Inbound head-to-head

The full results, with BIRD, FRR and GoBGP, are in
[HEADTOHEAD.md](../../ironbgp-loadtest/HEADTOHEAD.md#results). ironbgpd's
inbound figures against earlier builds, in one session, same harness and
workload (the `a42b6ba` and `c6866d0` rows are 3 interleaved runs, the others
2 runs at 4 and 8 peers):

| Build | 4 peers converge | 4 peers CPU | 8 peers converge | 8 peers CPU | 8 peers peak RSS |
|---|---|---|---|---|---|
| `a42b6ba` (2026-12-02, published) | 7.73 s [7.52–11.79] | 10.9 s | 22.4 s [22.2–22.5] | 29.3 s | 2,257 MiB |
| `3197a95` (2026-12-04) | 8.30 s [8.17–8.44] | 11.6 s (+6 %) | 23.3 s [23.0–23.6] | 30.3 s (+3 %) | 2,258 MiB |
| `7e9996d` (2026-12-06) | 8.55 s [8.51–8.60] | 11.9 s (+10 %) | 26.2 s [25.2–27.1] | 33.5 s (+14 %) | 2,257 MiB |
| `c6866d0` (2026-12-11) | 9.96 s [9.69–10.20] | 13.5 s (+24 %) | 28.4 s [25.1–28.5] | 36.1 s (+23 %) | 2,364 MiB |

At one peer the two end builds are level (1.11 s against 1.18 s), and
`c6866d0` peaks 65 MiB lower (406 against 471 MiB).

## Failures

Every failed run is listed here; none is in a median.

- **Receiver reset during a dump (IPv6 3M, run 1).** 0.5 s after the session
  came up, with 316,476 of 3,000,000 routes imported, the BIRD receiver reset
  the TCP connection. Neither side sent a NOTIFICATION; ironbgpd logged the
  session down as "unclean". The capture up to the reset parses as 2,355
  well-formed UPDATEs (555,780 prefixes) with no gaps, and BIRD logged nothing
  at the levels the harness configures. The cause is not identified. It did
  not happen in the other 11 runs of this matrix, or in the 16 of 2026-12-04.
  The run is not in the medians and was not repeated as such; the IPv6 3M
  point has two later runs instead (4 and 5).
- **Harness port taken at start (IPv4 3M run 3, IPv6 3M run 3, 2.9M one
  receiver runs 1 and 2).** All four started within 90 s of each other. The
  daemon logged that its metrics port, 59374, was already in use, and the
  harness's first connection was refused, before any route was originated.
  The harness's fixed ports (59372, 59374) lie inside Linux's ephemeral port
  range (32768–60999), where an outgoing connection from other work on the
  host can hold one; that was not confirmed. Make-up runs replaced them: IPv4
  3M run 4, IPv6 3M runs 4 and 5, and two more 2.9M runs.
- **BGP port still in use (head-to-head, first session).** GoBGP at four peers
  run 3, and ironbgpd at eight peers run 1, found the listening address still
  taken 15 s after the previous run ended; the harness refused to start them,
  as designed. What held it was not identified. The second session had no
  failures.

## What got worse, and what could not be compared

- **Inbound processing from several peers.** 23–24 % more CPU and 27–29 %
  longer convergence at 4 and 8 peers than `a42b6ba`, in the same session
  (table above). The two builds between them put the increase in at least two
  steps: a few per cent by `3197a95`, about 10–14 % by `7e9996d`, the rest
  after. It was not bisected further, and the cause is not identified. One
  peer is unchanged.
- **Memory after origination, before any session**, rose: IPv4 3M 749 →
  817 MiB, IPv4 1M 293 → 336 MiB, IPv6 3M 897 → 930 MiB, IPv6 1M 356 →
  370 MiB. Steady memory, after the table is sent, fell by more. Not
  investigated.
- **Block latency during a full send, at the median.** The p50 rose at every
  point: IPv4 1M 17 → 27 ms, 3M 67 → 83 ms; IPv6 1M 3.9 → 6.5 ms, 3M 39 →
  48 ms. The p99 moved both ways (IPv4 1M 136 → 152 ms and IPv6 1M 94.5 →
  114 ms up; IPv4 3M 286 → 268 ms and IPv6 3M 248 → 182 ms down), and the
  block-and-unblock tail at IPv4 3M rose (p99 263 → 299 ms, max 355 →
  446 ms). The mid-dump API p99 at IPv4 rose from 7–8 ms to 10–12 ms. The host
  was busier than on 2026-12-04 (load average 0.6–6.7 at run start against
  0.7–1.9), so these cannot be put on the daemon from this run alone. All are
  within the targets.
- **Improved without being aimed at:** a block made while the receiver's
  session is torn down now answers in under 1 ms (API max), against 21 ms at
  1M and 56 ms at 3M on 2026-12-04.
- **Placement.** GoBGP and BIRD, unchanged, measured slower than before in
  several rows (GoBGP's 3M dump 20.1 → 23.0 s; the head-to-head). Differences
  of that size in ironbgpd's capacity figures are not findings.
- **Could not be compared:** 2.9M has no earlier capacity row (ADR-084's
  figures used an FRR receiver); the 2026-12-02 ironbgpd dumps failed, so only
  origination compares with that date; matrices not repeated are listed under
  Caveats. The wire-latency negative controls of 2026-12-04 were not
  repeated; the parser is unchanged.

## Caveats

- **Placement and load differ from the earlier runs** (see Run context). The
  head-to-head shows the size of that effect on daemons that did not change:
  BIRD's and GoBGP's medians moved by up to several seconds between the two
  sessions of this run. ironbgpd's own build comparison was made within one
  session for this reason.
- **Loopback, one host, BIRD receivers.** Not the target router software
  (#287), and no network delay.
- **One attribute set, synthetic prefixes, 4,096-octet messages**, as before.
- **Short runs**, 2 to 7 minutes each; not a soak.
- **Lock figures are bucket upper bounds.**
- **Not repeated:** 2M and 4M routes; the Extended Messages matrices (`B`,
  `C1x`); `--sessions-first` (`D`); the threshold search (`E`); the negative
  controls and the dhat profile of 2026-12-02; the 2026-12-03 paced-walk A/B.
  Their rows describe builds that no longer exist, and stand as history.

## Raw data

The run directories (packet captures, daemon and BIRD logs, `changes.tsv`,
`/metrics` scrapes, per-run load) and the scripts that produced the tables
(the per-run wrapper, the queues, the parser and the aggregators) are kept
outside the repository.
