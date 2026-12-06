# 2026-12-04: IPv4 and IPv6 at 1M and 3M routes, one receiver, on `main` after #429

A fresh capacity measurement of `main` in the deployment shape: one
pathvectord originating 1M or 3M routes through its API and sending them over
eBGP to one receiver, with changes made during and after a full send. Both
address families, 3 interleaved runs per point. As a baseline, `main` at
`d06ba43` (after #411, before #424, #427 and #429) ran once per point.

Changes since the last recorded runs
([2026-12-03](2026-12-03-outbound-walk.md), at `12ddd3c`):

- [#386](https://github.com/dbrucknr/pathvector/pull/386): the paced table walk
  (the 2026-12-03 run measured this PR's branch);
- [#411](https://github.com/dbrucknr/pathvector/pull/411): session queue 16
  deep, `TCP_NOTSENT_LOWAT` 64 KiB, `TCP_NODELAY`;
- [#412](https://github.com/dbrucknr/pathvector/pull/412): a teardown
  re-propagates only what changed;
- [#424](https://github.com/dbrucknr/pathvector/pull/424): chunked listings,
  GR expiry;
- [#427](https://github.com/dbrucknr/pathvector/pull/427): re-resolution after
  a kernel route change;
- [#425](https://github.com/dbrucknr/pathvector/pull/425): `capacity --family
  ipv6`;
- [#429](https://github.com/dbrucknr/pathvector/pull/429): Loc-RIB and
  Adj-RIB-Out memory.

The rows are also in [`capacity.csv`](capacity.csv), with `date` 2026-12-04
and scenarios `R-main` and `R-base`. These are the first IPv6 rows.

## Run context

| | |
|---|---|
| Date | 2026-12-04, 20:36–21:01 local time, 16 runs |
| pathvectord commit | **main**: `3197a95032c130d7bf07805e1b6807f5cb4e32c2` (`main`, #429 merged). **base**: `d06ba43f53b392f214a822712f48964b02b947f3` (`main` after #394; includes #411, not #424, #427 or #429) |
| Harness commit | `capacity` built from `3197a95`, used for both builds. The harness prints "with uncommitted changes" because this PR's documentation edits were in the work tree when it ran. No source file was changed, and the binaries were built before the edits |
| pathvectord build | release profile, jemalloc, rustc 1.99.0 (b940084d7 2026-09-28). Each binary was copied aside before the matrix, so a rebuild could not change it mid-run |
| BIRD (receiver) | 3.4.1, image `h2h-bird:3.4.1` (ID `c03955b37e2b`) |
| Packet capture | tcpdump in `nicolaka/netshoot:v0.17` (ID `7c6d613e96cb`), host network, on `lo` |
| CPU | 13th Gen Intel Core i9-13900K, 32 threads; governor `performance`, EPP `performance` (printed by the harness) |
| RAM, kernel, OS, Docker | 125.6 GiB; Linux 7.2.15-76070215-generic; Pop!_OS 24.04 LTS; Docker 29.10.1 |
| Transport | loopback on one host |
| Other load | The host is shared with other agents' builds and tests. Each run held the shared benchmark lock (`flock -o`), so no two benchmarks overlapped, and started only once the 1-minute load average was below 2 (one run waited 80 s). Load average at start 0.73–1.86, at end 0.73–1.56; no `cargo`, `rustc` or `cargo-nextest` process was running at the start or end of any run. Per-run figures are in the tables |

**Order.** For each run index, scales 1M then 3M, and IPv4 then IPv6 at each.
The baseline ran in run 1, right after `main` at the same point. Every run
passed; none was discarded.

## Method

### Command (per build, family, scale and run)

```
flock -o <bench lock> ./capacity --daemons pathvectord --family <ipv4|ipv6> \
  --scales <N> --receivers 1 --runs 1 \
  --phases advertise,change-during-dump,reset,burst,replay --change-after 100 \
  --bursts 100000 --burst-reps 2 --burst-scales <N> --replay-scales <N> \
  --timeout-secs 900 --pathvectord-bin <binary> --work-dir <dir>
```

The harness defaults also apply:

- 4,096-octet messages (Extended Messages off);
- `change-during-dump`: 3 re-dumps per run, a change every 20 ms, at most 16
  in flight; 100 control changes after each dump (`--change-after 100`);
- 100 blocks during each receiver teardown;
- workload: IPv4 `/32`s with every 32nd a `/24`; IPv6, of every 32 prefixes,
  24 `/128`s (each in its own `/64`), 7 `/64`s and one `/48`. One attribute
  set. Change prefixes are `/32`s from 100.64.0.0/10 or `/128`s from
  `fd64::/16`.

### Where each number comes from

- **From the harness** (`results.md`, copied unrounded into the CSV):
  - originate time and RSS after origination;
  - steady RSS, which is RSS after the advertise dump (`VmRSS`);
  - bytes per route: (RSS − the empty process's RSS) / N;
  - reset and replay times;
  - lock figures, which are bucket upper bounds of
    `pathvectord_state_lock_{hold,wait}_seconds` over the advertise window and
    the change-during-dump window;
  - API latency of each change.
- **From a packet capture** (tcpdump on loopback). This is the method of #411
  and #429. A script reassembles the daemon→receiver TCP stream and parses
  BGP UPDATEs, including `MP_REACH_NLRI`/`MP_UNREACH_NLRI`.
  - **Block latency:** from the call's wall-clock start (the harness's
    `changes.tsv`) to the capture time of the first UPDATE carrying that
    prefix in the right direction (an announcement for a block, a withdrawal
    for an unblock).
    - "Mid-dump" changes were made during one of the three re-dumps.
    - "Steady" changes are the after-dump controls, 100 per dump.
    - The harness classifies changes from daemon `/metrics`. The latency
      itself is read only from the capture.
  - **Established→End-of-RIB:** from the first dump's SYN to its End-of-RIB.
    For IPv4, End-of-RIB is an empty UPDATE. For IPv6, it is an UPDATE whose
    only attribute is an empty `MP_UNREACH_NLRI` for AFI 2 / SAFI 1
    (RFC 4724 §2).
  - **Originate → End-of-RIB:** originate time plus Established→End-of-RIB.
    It leaves out the harness's own pause between the two.

The BIRD CLI is not used for latency. At 3M it answers after-dump readings
about 0.47 s late even in steady state (`chg_after_vis_p50_ms` in the CSV),
so it cannot resolve a 100 ms target.

**Checking the join** (negative controls on the `main` 1M IPv4 run 1
capture):

- Removing every 10th wire observation raised "changes not seen on the
  wire" from 0 to 104.
- Adding 200 ms to every capture time raised the steady p99 from 0.65 ms to
  200.65 ms.

**Capture gaps.** tcpdump lost bytes in some flows: 1–9 gaps in 10 of the 16
runs, with "0 packets dropped by kernel". The parser resynchronises on the
next BGP marker. A change whose UPDATE fell in a gap is either reported as not
seen, or matched to a later UPDATE for the same prefix. Either way the gap
can only add latency, never hide it. One change was not seen in total, in the
baseline's IPv6 3M run, which had a gap.

## Headline

`main` at `3197a95`, median [min–max] over 3 runs. "Block p99" is the
announcement of a blocked prefix, measured on the wire.

| Family | Routes | Steady RSS | Bytes/route (steady) | Originate → End-of-RIB | Block p99, during a full send | Block p99, steady |
|---|---|---|---|---|---|---|
| IPv4 | 1M | 473 MiB [473–475] | 478 [478–480] | 2.41 s [2.40–2.42] | 136 ms [106–161] | 0.53 ms [0.52–0.58] |
| IPv4 | 3M | 1,102 MiB [1,100–1,104] | 379 [379–380] | 7.54 s [7.51–7.60] | 286 ms [277–290] | 0.58 ms [0.58–0.60] |
| IPv6 | 1M | 551 MiB [551–554] | 560 [560–563] | 2.50 s [2.49–2.53] | 94.5 ms [88.0–97.3] | 0.65 ms [0.60–0.67] |
| IPv6 | 3M | 1,285 MiB [1,284–1,285] | 443 [443–443] | 7.84 s [7.83–7.87] | 248 ms [226–248] | 0.57 ms [0.56–0.65] |

**Targets** (provisional): block p99 ≤ 100 ms in steady state, ≤ 500 ms
during a full send.

- Steady state is met in every run, under 1 ms.
- During a full send it is met in every run: the highest p99 was 290 ms (IPv4
  3M). The highest single change, block or unblock, took 431 ms (IPv6 3M).

## Results

Each cell is the median [min–max] over runs; the baseline is one run.
"Re-dump" is the longest of the three change-during-dump re-dumps, from the
first UPDATE to End-of-RIB. These re-dumps go to a receiver that has just
cleared its table, and they carry the changes.


#### IPv4, 1,000,000 routes

| metric | main `3197a95`, median [min–max] (n=3) | pre-#429 `d06ba43` (n=1) |
|---|---|---|
| load1 start | 1.50 [1.21–1.86] | 1.41 |
| load1 end | 1.12 [0.91–1.41] | 1.18 |
| originate s | 1.55 [1.55–1.55] | 1.65 |
| RSS after origination MiB | 293 [292–295] | 396 |
| bytes/route after origination | 289 [288–292] | 398 |
| Established→End-of-RIB on the wire s | 0.859 [0.851–0.873] | 0.937 |
| originate + Established→End-of-RIB s | 2.41 [2.40–2.42] | 2.59 |
| steady RSS (after the dump) MiB | 473 [473–475] | 593 |
| steady bytes/route | 478 [478–480] | 604 |
| peak RSS MiB | 474 [472–478] | 593 |
| UPDATEs in the first dump | 1,539 [1,509–1,548] | 1,541 |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 2.28 [1.86–2.30] | 2.00 |
| mid-dump changes (n) | 410 [404–464] | 410 |
| mid-dump block, wire p50 ms | 17.2 [9.26–18.5] | 11.3 |
| mid-dump block, wire p99 ms | 136 [106–161] | 134 |
| mid-dump block+unblock, wire p99 ms | 134 [106–164] | 130 |
| mid-dump block+unblock, wire max ms | 167 [144–196] | 199 |
| mid-dump API p99 ms | 7.10 [6.50–7.40] | 6.50 |
| steady-state changes (n) | 627 [617–630] | 623 |
| steady block, wire p99 ms | 0.532 [0.52–0.584] | 0.559 |
| steady block+unblock, wire p99 ms | 0.655 [0.603–30.6] | 0.609 |
| steady block+unblock, wire max ms | 56.5 [42.4–154] | 43.3 |
| changes not seen on the wire | 0 [0–0] | 0 |
| advertise lock hold max s (bucket) | 0.004 [0.004–0.004] | 0.004 |
| change-dumps lock hold max s (bucket) | 0.003 [0.003–0.004] | 0.003 |
| change-dumps gRPC wait max s (bucket) | 0.004 [0.004–0.005] | 0.005 |
| block during teardown, API max ms | 21.2 [21.1–22.9] | 19.6 |
| reset s | 1.00 [0.805–1.01] | 1.00 |
| replay s | 2.50 [2.49–2.52] | 2.68 |

#### IPv4, 3,000,000 routes

| metric | main `3197a95`, median [min–max] (n=3) | pre-#429 `d06ba43` (n=1) |
|---|---|---|
| load1 start | 0.9 [0.73–1.08] | 1.39 |
| load1 end | 1.35 [1.30–1.39] | 1.56 |
| originate s | 4.68 [4.68–4.69] | 5.01 |
| RSS after origination MiB | 749 [742–753] | 1,074 |
| bytes/route after origination | 256 [253–257] | 369 |
| Established→End-of-RIB on the wire s | 2.86 [2.84–2.91] | 2.93 |
| originate + Established→End-of-RIB s | 7.54 [7.51–7.60] | 7.94 |
| steady RSS (after the dump) MiB | 1,102 [1,100–1,104] | 1,462 |
| steady bytes/route | 379 [379–380] | 505 |
| peak RSS MiB | 1,104 [1,102–1,107] | 1,465 |
| UPDATEs in the first dump | 4,666 [4,541–4,698] | 4,680 |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 12.0 [12.0–12.4] | 11.8 |
| mid-dump changes (n) | 990 [875–1,025] | 895 |
| mid-dump block, wire p50 ms | 66.6 [65.8–67.8] | 68.3 |
| mid-dump block, wire p99 ms | 286 [277–290] | 286 |
| mid-dump block+unblock, wire p99 ms | 263 [246–277] | 263 |
| mid-dump block+unblock, wire max ms | 355 [328–417] | 415 |
| mid-dump API p99 ms | 8.10 [4.90–8.30] | 7.60 |
| steady-state changes (n) | 628 [620–634] | 633 |
| steady block, wire p99 ms | 0.584 [0.583–0.597] | 0.519 |
| steady block+unblock, wire p99 ms | 0.652 [0.63–0.656] | 0.687 |
| steady block+unblock, wire max ms | 90.2 [0.719–109] | 80.7 |
| changes not seen on the wire | 0 [0–0] | 0 |
| advertise lock hold max s (bucket) | 0.005 [0.004–0.005] | 0.005 |
| change-dumps lock hold max s (bucket) | 0.004 [0.004–0.004] | 0.004 |
| change-dumps gRPC wait max s (bucket) | 0.003 [0.003–0.004] | 0.003 |
| block during teardown, API max ms | 56.1 [54.4–57.3] | 54.3 |
| reset s | 2.82 [2.81–2.82] | 3.02 |
| replay s | 7.88 [7.86–7.89] | 8.22 |

#### IPv6, 1,000,000 routes

| metric | main `3197a95`, median [min–max] (n=3) | pre-#429 `d06ba43` (n=1) |
|---|---|---|
| load1 start | 1.12 [0.91–1.18] | 1.11 |
| load1 end | 1.08 [0.73–1.11] | 0.9 |
| originate s | 1.55 [1.54–1.56] | 2.70 |
| RSS after origination MiB | 356 [354–356] | 3,055 |
| bytes/route after origination | 356 [354–356] | 3,186 |
| Established→End-of-RIB on the wire s | 0.953 [0.939–0.979] | 1.75 |
| originate + Established→End-of-RIB s | 2.50 [2.49–2.53] | 4.46 |
| steady RSS (after the dump) MiB | 551 [551–554] | 3,299 |
| steady bytes/route | 560 [560–563] | 3,441 |
| peak RSS MiB | 555 [550–561] | 3,308 |
| UPDATEs in the first dump | 4,680 [4,641–4,746] | 4,198 |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 1.96 [1.96–2.04] | 2.66 |
| mid-dump changes (n) | 451 [446–456] | 653 |
| mid-dump block, wire p50 ms | 3.87 [3.81–4.02] | 1.95 |
| mid-dump block, wire p99 ms | 94.5 [88.0–97.3] | 69.8 |
| mid-dump block+unblock, wire p99 ms | 87.1 [85.2–94.5] | 66.6 |
| mid-dump block+unblock, wire max ms | 104 [104–112] | 87.9 |
| mid-dump API p99 ms | 5.60 [5.20–5.80] | 6.20 |
| steady-state changes (n) | 628 [622–629] | 624 |
| steady block, wire p99 ms | 0.654 [0.603–0.667] | 0.631 |
| steady block+unblock, wire p99 ms | 0.667 [0.572–0.68] | 0.631 |
| steady block+unblock, wire max ms | 20.6 [3.90–29.2] | 20.3 |
| changes not seen on the wire | 0 [0–0] | 0 |
| advertise lock hold max s (bucket) | 0.004 [0.003–0.004] | 0.004 |
| change-dumps lock hold max s (bucket) | 0.004 [0.003–0.004] | 0.003 |
| change-dumps gRPC wait max s (bucket) | 0.005 [0.004–0.005] | 0.005 |
| block during teardown, API max ms | 21.2 [21.1–22.6] | 19.4 |
| reset s | 1.01 [1.00–1.01] | 1.81 |
| replay s | 2.70 [2.67–2.71] | 4.67 |

#### IPv6, 3,000,000 routes

| metric | main `3197a95`, median [min–max] (n=3) | pre-#429 `d06ba43` (n=1) |
|---|---|---|
| load1 start | 1.35 [1.30–1.56] | 1.49 |
| load1 end | 1.49 [1.32–1.50] | 1.21 |
| originate s | 4.60 [4.59–4.63] | 8.09 |
| RSS after origination MiB | 897 [897–898] | 9,025 |
| bytes/route after origination | 308 [308–308] | 3,149 |
| Established→End-of-RIB on the wire s | 3.24 [3.23–3.26] | 5.61 |
| originate + Established→End-of-RIB s | 7.84 [7.83–7.87] | 13.7 |
| steady RSS (after the dump) MiB | 1,285 [1,284–1,285] | 9,502 |
| steady bytes/route | 443 [443–443] | 3,315 |
| peak RSS MiB | 1,287 [1,285–1,290] | 9,503 |
| UPDATEs in the first dump | 14,117 [13,501–14,237] | 12,333 |
| re-dump first UPDATE→End-of-RIB s (max of 3) | 11.7 [11.7–11.8] | 12.0 |
| mid-dump changes (n) | 1,080 [1,055–1,102] | 1,117 |
| mid-dump block, wire p50 ms | 39.0 [38.8–43.0] | 5.61 |
| mid-dump block, wire p99 ms | 248 [226–248] | 194 |
| mid-dump block+unblock, wire p99 ms | 235 [226–258] | 228 |
| mid-dump block+unblock, wire max ms | 387 [374–431] | 368 |
| mid-dump API p99 ms | 5.00 [4.60–5.20] | 5.40 |
| steady-state changes (n) | 624 [616–627] | 628 |
| steady block, wire p99 ms | 0.57 [0.564–0.653] | 0.59 |
| steady block+unblock, wire p99 ms | 0.597 [0.59–0.653] | 0.625 |
| steady block+unblock, wire max ms | 48.2 [6.25–81.7] | 88.0 |
| changes not seen on the wire | 0 [0–0] | 1 (capture gap) |
| advertise lock hold max s (bucket) | 0.005 [0.004–0.005] | 0.005 |
| change-dumps lock hold max s (bucket) | 0.005 [0.004–0.005] | 0.004 |
| change-dumps gRPC wait max s (bucket) | 0.003 [0.003–0.005] | 0.004 |
| block during teardown, API max ms | 56.5 [55.8–57.2] | 54.3 |
| reset s | 3.02 [3.02–3.22] | 5.63 |
| replay s | 8.03 [8.02–8.04] | 14.1 |

## Against earlier results

**Against the pre-#429 baseline** (`d06ba43`, same session, same harness):

- **Memory.** Steady RSS at 3M fell from 9,502 to 1,285 MiB for IPv6 and from
  1,462 to 1,102 MiB for IPv4. At 1M it fell from 3,299 to 551 MiB (IPv6) and
  593 to 473 MiB (IPv4). These agree with #429's own measurement (IPv6 3M
  9,502 → 1,284 MiB). IPv6 now costs about 1.2× what IPv4 does per route
  (443 against 379 bytes at 3M), not 6.6×.
- **IPv6 send time.** Originate → End-of-RIB at 3M fell from 13.7 s to 7.84 s,
  and replay from 14.1 s to 8.0 s. The IPv6 send is now as fast as IPv4's.
- **IPv6 mid-dump block latency rose.** At 3M the p50 went from 5.6 to 39 ms
  and the p99 from 194 to 248 ms; at 1M the p99 went from 70 to 95 ms. Both
  stay within the 500 ms target. #429 saw the same and explains it: the
  pre-#429 IPv6 dump was CPU-bound in the prefix tree, so the session queue
  was rarely full when a change arrived. Now that the dump is faster, a change
  waits behind a full queue, as an IPv4 change already did.
- **IPv4 latency is unchanged.** The baseline sits inside or next to main's
  range in every latency row. This baseline is one run, so a difference
  smaller than main's own spread is not a finding.

**Against 2026-12-03** (`12ddd3c`, the #386 branch, IPv4 only, BIRD-CLI
latency, 3 runs). Same host and receiver; the CSV columns compare directly.

| IPv4 | 2026-12-03 (`WB`) | 2026-12-04 (`R-main`) |
|---|---|---|
| RSS after the dump, 1M | 970 MiB | 473 MiB |
| RSS after the dump, 3M | 2,601 MiB | 1,102 MiB |
| Dump, 3M (harness, 200 ms polls) | 4.02 s | 2.82 s |
| Reset, 3M | 4.02 s | 2.82 s |
| Replay, 3M | 9.25 s | 7.88 s |
| Mid-dump API p99, 3M | 52.3 ms | 8.1 ms |
| Mid-dump visible at the BIRD CLI, p50, 3M | 1,716 ms | 529 ms |

The CLI figure includes BIRD's slow answers at 3M. On the wire, a mid-dump
block now arrives in 67 ms (p50) and 286 ms (p99) at 3M. #411 measured the
pre-#411 code on the wire at 508 ms (p50) and 3,947 ms (p99).

**Against 2026-12-02.** That run could not send a full table: every
pathvectord dump above about 208,000 routes reset the session (#281). Every
1M and 3M dump here passed, in both families.

## What missed

- **No target was missed.** Every run met both block-latency targets.
- **Steady-state unblocks have a tail.** Steady blocks reached the wire within
  5.1 ms in every run, `main` and baseline. The tail is all unblocks: their
  withdrawals reached the wire within 1 ms in most cases, but the slowest one
  took over 100 ms in two of the twelve `main` runs (154 ms at IPv4 1M,
  109 ms at IPv4 3M), and their per-run p99 reached 61.5 ms. The baseline
  shows the same shape (up to 88 ms). The cause is not identified. The
  harness's lock windows exclude the after-dump controls, so they don't
  cover these changes.
- **IPv6 latency during a dump** is higher than before #429 (see above). It
  is within target.
- **Re-dumps to a cleared receiver take about 12 s at 3M,** against about 3 s
  for the first dump, in both builds and both families. The re-dumps carry
  the changes and run while BIRD is still clearing its old table. #411 saw
  the same (11.4–11.8 s). This was not investigated here.

## Caveats

- **Loopback, one host.** The receiver is BIRD 3.4.1, not the target router
  software (#287). There is no network delay. #411 measured +1 to +30 ms of
  round-trip time with netem, and that was not repeated here.
- **One receiver, one attribute set**, 4,096-octet messages.
- **Synthetic workload.** The IPv6 mix is mostly `/128`s with distinct
  interface IDs. #429 also measured a random-`/128` mix; this run did not.
- **Short runs.** About 2 minutes each. They are not a soak (#236, #286).
- **The baseline is one run per point.** Its latency rows are indicative
  only.
- **Lock figures are bucket upper bounds,** not exact maxima.
- **Capture gaps** (see Method) can only make the wire latencies higher.

## Raw data

The run directories (pcaps, daemon and BIRD logs, `changes.tsv`, `/metrics`
scrapes, per-run `uptime`) are about 2 GB and are kept outside the
repository. The scripts that produced the tables are with them: the queue,
the per-run wrapper, the pcap parser and the aggregator.
