# Head-to-head: ironbgpd and other open-source BGP daemons on a real table

One machine, two directions:

- **Inbound** (`just headtohead`): how fast each daemon takes in full tables
  from 1, 4 and 8 eBGP peers, and what that costs in memory and CPU.
- **[Outbound](#outbound-sending-a-table---mode-outbound)**
  (`just headtohead-outbound`): how fast each sends routes it originates to
  one receiver.

A third mode compares outcomes instead of speed: the
[reference scenarios](#reference-scenarios---mode-reference).

Measured 2026-12-24. Earlier inbound results:
[2026-12-22](#earlier-results-2026-12-22),
[2026-12-11](#earlier-results-2026-12-11) and
[2026-12-02](#earlier-results-2026-12-02).

## Findings

From the 2026-12-24 runs, ironbgpd at `b25b0759`:

- **ironbgpd uses the least memory at every size**, in both directions. Taking
  in 1, 4 and 8 full tables: 258, 635 and 1,145 MiB, against 404, 850 and
  1,457 MiB for BIRD, the next lowest. On 2026-12-22 ironbgpd used 411, 1,227
  and 2,369 MiB and BIRD was lowest.
- **One peer: ironbgpd converges fastest.** 1.14 s, against RustyBGP's 1.32 s
  and BIRD's 1.51 s.
- **Four and eight peers: RustyBGP converges fastest**, 6.00 s and 12.47 s,
  with 5.7 and 7.2 times ironbgpd's memory. At four peers ironbgpd and GoBGP
  are level (8.07 and 8.09 s). At eight GoBGP is also ahead of ironbgpd
  (17.64 s against 22.38 s), with 270 s of CPU against 30.3 s; OpenBGPD is
  level with ironbgpd (22.86 s).
- **ironbgpd uses the least CPU at one and four peers** (1.2 and 11.7 s). At
  eight OpenBGPD uses less, 26.1 s against 30.3 s.
- **Sending 1,000,000 originated routes:** ironbgpd takes 0.89 s and BIRD
  0.96 s, which is within what the measurement can tell apart (see
  [Outbound](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/HEADTOHEAD.md#outbound-sending-a-table---mode-outbound)). RustyBGP takes
  1.67 s, FRR 2.52 s and GoBGP 3.86 s.
- **Holo could not be measured on full tables.** holod panicked in all nine
  runs, in the code that answers state queries
  (`holo-bgp/src/northbound/state.rs:582`), which the harness uses to see when
  the table is complete. With 20,000 routes it finished.
- **Compare daemons within one date, not across dates** (see Caveats).

## Results

2026-12-24. Medians of 3 runs (range in brackets). Every run started with the
CPU cooled (see Method). "Converge" is from the first UPDATE written until a
poll of the daemon's own table shows every peer's sentinel route. Memory is
the BGP process's peak resident set (`VmHWM`), summed over OpenBGPD's four
processes; CPU is user plus system time during the run.

| Peers | Daemon | Converge | Peak RSS | CPU |
|---|---|---|---|---|
| 1 | **ironbgpd** `b25b0759` | **1.14 s** (1.10–1.15) | **258 MiB** | **1.2 s** |
| 1 | RustyBGP 0.2.0 | 1.32 s (1.32–1.32) | 1,675 MiB | 1.4 s |
| 1 | BIRD 3.4.1 | 1.51 s (1.36–1.51) | 404 MiB | 1.7 s |
| 1 | GoBGP 4.12.0 | 3.01 s (2.97–3.08) | 972 MiB | 21.7 s |
| 1 | OpenBGPD 9.3 | 3.20 s (3.19–3.26) | 710 MiB | 4.6 s |
| 1 | FRR 10.7.1, input-queue-limit 1000000 | 6.54 s (6.49–6.57) | 1,035 MiB | 6.9 s |
| 1 | FRR 10.7.1, defaults | 35.47 s (35.46–35.84) | 1,033 MiB | 7.5 s |
| 4 | **RustyBGP 0.2.0** | **6.00 s** (5.59–6.26) | 3,634 MiB | 13.3 s |
| 4 | ironbgpd `b25b0759` | 8.07 s (7.91–8.08) | **635 MiB** | **11.7 s** |
| 4 | GoBGP 4.12.0 | 8.09 s (8.08–8.13) | 3,332 MiB | 120.5 s |
| 4 | OpenBGPD 9.3 | 11.03 s (11.01–11.13) | 1,488 MiB | 13.3 s |
| 4 | BIRD 3.4.1 | 13.07 s (12.74–13.17) | 850 MiB | 17.3 s |
| 4 | FRR 10.7.1, input-queue-limit 1000000 | 17.91 s (17.81–17.97) | 2,314 MiB | 18.0 s |
| 4 | FRR 10.7.1, defaults | 45.34 s (44.39–46.36) | 2,309 MiB | 21.2 s |
| 8 | **RustyBGP 0.2.0** | **12.47 s** (12.23–12.52) | 8,290 MiB | 58.1 s |
| 8 | GoBGP 4.12.0 | 17.64 s (17.43–17.66) | 6,454 MiB | 270.0 s |
| 8 | ironbgpd `b25b0759` | 22.38 s (22.15–22.62) | **1,145 MiB** | 30.3 s |
| 8 | OpenBGPD 9.3 | 22.86 s (22.86–23.00) | 2,538 MiB | **26.1 s** |
| 8 | BIRD 3.4.1 | 33.47 s (29.09–34.76) | 1,457 MiB | 44.6 s |
| 8 | FRR 10.7.1, input-queue-limit 1000000 | 36.64 s (36.64–36.77) | 4,003 MiB | 36.8 s |
| 8 | FRR 10.7.1, defaults | 62.96 s (62.26–63.85) | 3,996 MiB | 42.9 s |

All rows but FRR's raised limit are from one session. That one ran 31 minutes
after the session ended, following the last outbound runs. FRR at its defaults is
held up by its read flow control. The daemons had all 32 hardware threads.
Holo's nine runs failed (see Findings).

### Prefixes and best routes

Peers send 1,097,777, 4,337,441 and 8,632,596 prefixes in total for 1, 4 and 8
peers. The counts below are from 2026-12-02 and 2026-12-11, and were the same
again on 2026-12-24 (BIRD's without the default route, see below). The
daemons do not keep identical tables, because they apply different RFC rules
to the same input. With one peer:

| | Best routes, 1 peer | BLACKHOLE without agreement (4 routes) |
|---|---|---|
| ironbgpd | 1,097,774 | not accepted (RFC 7999 §3.3) |
| BIRD 3.4.1 | 1,097,779 | accepted |
| FRR 10.7.1 | 1,097,778 | accepted |
| GoBGP 4.12.0 | 1,097,778 | accepted |

Each count includes one sentinel per peer. BIRD's count above also includes
the host's default route, which BIRD learns from the kernel to resolve next
hops; its BGP routes number 1,097,778. The route does not change any timing,
because a run converges when every sentinel is in the table, not at a count.
It also cannot hide a missing route from the 99 % table check. Since
2026-12-22, the harness counts only BIRD's best routes learned over BGP or
configured (`show route primary where source ~ [ RTS_BGP, RTS_STATIC ]
count`). The default route appears about a second after BIRD starts, so a
run shorter than that used to see the count change during its stability
check. This
peer's table has no `AS_SET` routes (which ironbgpd, BIRD and FRR withdraw,
RFC 9774 §3); other peers' tables have a few. The differences are under
0.01 % of the table and do not affect the timings materially.

## Earlier results (2026-12-22)

Measured 2026-12-22 with ironbgpd at `5c71cc0`, on the same machine, before
each peer began prepending its own AS to every path
([workload change](#workload-change-2026-12-22)) and with the daemons on 16
hardware threads. Kept for comparison; the [current results](#results)
supersede them.

### Findings (2026-12-22)

- **ironbgpd takes routes in from several peers faster than on 2026-12-11.**
  In one session with the 2026-12-11 build (`c6866d0`, alternating, 3 runs
  each), `5c71cc0` used 8 % less CPU at four peers and 9 % less at eight, and
  converged 10 % and 12 % sooner. One peer is level.
- **Most of the slowdown reported on 2026-12-11 came from that day's busy
  host.** On 2026-12-11, `c6866d0` used 36.1 s of CPU at eight peers, against
  29.3 s for the 2026-12-02 build (`a42b6ba`) in the same session. On
  2026-12-22, on a quiet host, `c6866d0` used 31.1 s. `a42b6ba` was not
  re-run, so what remains of the difference has not been measured within one
  session (see
  [the 2026-12-22 report](../ironbgp-stress/results/2026-12-22-remeasure.md#inbound-head-to-head)).

### Results (2026-12-22)

2026-12-22, before the AS prepend (the last run without it; see "Workload
change" under
[Method](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/HEADTOHEAD.md#workload-change-2026-12-22)).
Medians of 3 runs in one session (range in brackets); every
requested run completed. Every run started with the CPU cooled (see Method).
"Converge" is from the first UPDATE written until a poll of the daemon's own
table shows every peer's sentinel route. Memory is the BGP process's peak
resident set (`VmHWM`); CPU is its user plus system time during the run.

| Peers | Daemon | Converge | Peak RSS | CPU |
|---|---|---|---|---|
| 1 | **ironbgpd** `5c71cc0` | **1.14 s** (1.13–1.15) | 411 MiB | **1.2 s** |
| 1 | BIRD 3.4.1 | 1.44 s (1.43–1.45) | **401 MiB** | 1.6 s |
| 1 | FRR 10.7.1, input-queue-limit 1000000 | 6.54 s (6.46–6.60) | 1,033 MiB | 6.6 s |
| 1 | GoBGP 4.12.0 | 3.06 s (3.06–3.09) | 1,011 MiB | 16.2 s |
| 4 | **ironbgpd** `5c71cc0` | **7.60 s** (7.58–7.65) | 1,227 MiB | **10.9 s** |
| 4 | BIRD 3.4.1 | 11.92 s (8.82–13.94) | **844 MiB** | 15.4 s |
| 4 | FRR 10.7.1, input-queue-limit 1000000 | 17.06 s (17.03–17.40) | 2,308 MiB | 17.2 s |
| 4 | GoBGP 4.12.0 | 8.00 s (7.99–8.17) | 3,703 MiB | 77.9 s |
| 8 | ironbgpd `5c71cc0` | 21.26 s (21.15–21.38) | 2,369 MiB | **28.3 s** |
| 8 | BIRD 3.4.1 | 35.04 s (25.21–35.10) | **1,445 MiB** | 45.8 s |
| 8 | FRR 10.7.1, input-queue-limit 1000000 | 33.99 s (33.91–34.10) | 3,989 MiB | 34.1 s |
| 8 | **GoBGP 4.12.0** | **18.77 s** (18.42–18.89) | 7,185 MiB | 198.1 s |

ironbgpd, BIRD and GoBGP ran in one session. FRR ran in a session of its own
after it, with its input-queue limit raised. FRR at its defaults was not
re-measured; on 2026-12-02 it took 35.6, 45.9 and 63.2 s
([earlier results](HEADTOHEAD.md#results-2026-12-02)), held up by its read
flow control. FRR's zebra is not included (BGP routes are not passed to it).
No run found the listening address still in use.

**ironbgpd against the 2026-12-11 build, same session.** `c6866d0`, rebuilt
the same day, and `5c71cc0`, alternating, 3 runs each, ironbgpd only:

| Build | 1 peer converge | 4 peers converge | 4 peers CPU | 8 peers converge | 8 peers CPU | 8 peers peak RSS |
|---|---|---|---|---|---|---|
| `c6866d0` (2026-12-11) | 1.14 s (1.07–1.15) | 8.48 s (8.47–8.53) | 11.9 s | 23.94 s (23.89–23.95) | 31.1 s | 2,363 MiB |
| `5c71cc0` (2026-12-22) | 1.14 s (1.12–1.15) | 7.65 s (7.48–7.71) | 10.9 s (−8 %) | 21.12 s (20.95–21.22) | 28.2 s (−9 %) | 2,364 MiB |

## Earlier results (2026-12-11)

Measured 2026-12-11 with ironbgpd at `c6866d0`, on the same machine, with the
measurement confined to hardware threads 0–15 on a host busy with other work.
Kept for comparison; the [current results](#results) supersede them.

### Findings (2026-12-11)

From the 2026-12-11 runs, ironbgpd at `c6866d0`:

- **One peer: ironbgpd converges fastest.** 1.28 s for one collector peer's
  full table against BIRD's 1.62 s, GoBGP's 3.17 s and FRR's 6.65 s.
- **Four peers: GoBGP and ironbgpd are close.** 8.68 s and 9.16 s; BIRD
  takes 11.4 s. GoBGP spends 87 s of CPU on it, ironbgpd 12.6 s.
- **Eight peers: GoBGP converges fastest, by using many cores.** 19.7 s
  against ironbgpd's 29.2 s and BIRD's 33.2 s, with 213 s of CPU and 7.1 GB of
  memory. BIRD's runs spread widely (26.4–49.3 s); in the quieter of the two
  sessions BIRD (26.6 s) and ironbgpd (27.2 s) were level.
- **ironbgpd uses the least CPU at every size**: 1.4 s, 12.6 s and 36.9 s for
  1, 4 and 8 peers, against BIRD's 1.9 / 15.3 / 45.0 s.
- **BIRD 3 uses the least memory at four and eight peers** (843 MiB and
  1.44 GB, against ironbgpd's 1.22 and 2.36 GB). At one peer the two are
  level: 400 MiB for BIRD, 414 MiB for ironbgpd.
- **ironbgpd takes routes in more slowly than it did on 2026-12-02 when
  several peers send at once.** In a same-session comparison with the build
  the earlier results used (`a42b6ba`, interleaved, 3 runs each), ironbgpd at
  `c6866d0` needed 24 % more CPU at four peers (13.5 s against 10.9 s) and
  23 % more at eight (36.1 s against 29.3 s), and converged 29 % and 27 %
  later. One peer is unchanged (1.18 s against 1.11 s, overlapping ranges) and
  uses 14 % less memory (406 MiB against 471). Two builds in between put the
  increase in several steps rather than one change: see
  [the 2026-12-11 report](../ironbgp-stress/results/2026-12-11-remeasure.md#inbound-head-to-head).
  The cause is not identified.
- **The other daemons' figures moved too, with no change to them.** The same
  images ran on the same host, but with the measurement confined to 16
  hardware threads and under more load from the host's other work (see
  Caveats). Compare daemons within one date, not across dates.

### Results (2026-12-11)

2026-12-11. Medians of 6 runs in two sessions of 3 (range in brackets);
"Runs" counts the runs a median covers when one failed (see below). Every run
started with the CPU cooled (see Method). "Converge" is from the first UPDATE
written until a poll of the daemon's own table shows every peer's sentinel
route. Memory is the BGP process's peak resident set (`VmHWM`); CPU is its
user plus system time during the run.

| Peers | Daemon | Converge | Peak RSS | CPU | Runs |
|---|---|---|---|---|---|
| 1 | **ironbgpd** `c6866d0` | **1.28 s** (1.14–1.45) | 414 MiB | **1.4 s** | 6 |
| 1 | BIRD 3.4.1 | 1.62 s (1.40–1.91) | **400 MiB** | 1.9 s | 6 |
| 1 | FRR 10.7.1, input-queue-limit 1000000 | 6.65 s (6.60–6.65) | 1,034 MiB | 6.9 s | 3 |
| 1 | GoBGP 4.12.0 | 3.17 s (3.02–4.10) | 1,013 MiB | 17.9 s | 6 |
| 4 | ironbgpd `c6866d0` | 9.16 s (8.63–12.14) | 1,220 MiB | **12.6 s** | 6 |
| 4 | BIRD 3.4.1 | 11.36 s (10.22–21.22) | **843 MiB** | 15.3 s | 6 |
| 4 | FRR 10.7.1, input-queue-limit 1000000 | 18.3 s (18.3–18.8) | 2,307 MiB | 18.4 s | 3 |
| 4 | **GoBGP 4.12.0** | **8.68 s** (8.52–10.76) | 3,677 MiB | 87.2 s | 5 |
| 8 | ironbgpd `c6866d0` | 29.2 s (26.2–34.1) | 2,360 MiB | **36.9 s** | 5 |
| 8 | BIRD 3.4.1 | 33.2 s (26.4–49.3) | **1,444 MiB** | 45.0 s | 6 |
| 8 | FRR 10.7.1, input-queue-limit 1000000 | 38.5 s (37.8–38.8) | 3,989 MiB | 38.8 s | 3 |
| 8 | **GoBGP 4.12.0** | **19.7 s** (17.6–23.0) | 7,052 MiB | 213.1 s | 6 |

FRR ran in one session of 3 runs, after the other two (1-minute load average
2.8–4.7), with its input-queue limit raised. FRR at its defaults was not
re-measured; on 2026-12-02 it took 35.6, 45.9 and 63.2 s
([earlier results](HEADTOHEAD.md#results-2026-12-02)), held up by its read flow control.
FRR's zebra peaked at 8 MiB in every run (BGP routes are not passed to it) and
is not included.

The two sessions differed in host load. The first ran with a 1-minute load
average of 8–16 from other work on the host's other cores, the second at 4–8.
Medians by session, first / second: ironbgpd 1.40 / 1.16 s, 9.98 / 8.98 s and
34.1 / 27.2 s; BIRD 1.70 / 1.41 s, 12.23 / 10.37 s and 41.1 / 26.6 s; GoBGP
3.36 / 3.06 s, 10.76 / 8.62 s and 21.3 / 19.3 s. Pooling both was decided
before the second session ran.

Two runs failed in the first session, both before the daemon started: the
harness found the listening address still in use 15 s after the previous run
(GoBGP at four peers, run 3, and ironbgpd at eight peers, run 1, the run after
it). The harness's own check did its job; what held the port was not
identified.

**ironbgpd against its earlier build, same session.** The 2026-12-02 build
(`a42b6ba`, with the harness of that commit, which differs from today's only
in names) and `c6866d0`, interleaved, 3 runs each, ironbgpd only:

| Peers | Build | Converge | Peak RSS | CPU |
|---|---|---|---|---|
| 1 | `a42b6ba` (2026-12-02) | 1.11 s (1.05–1.44) | 471 MiB | 1.2 s |
| 1 | `c6866d0` (2026-12-11) | 1.18 s (1.10–1.27) | 406 MiB | 1.3 s |
| 4 | `a42b6ba` | 7.73 s (7.52–11.79) | 1,218 MiB | 10.9 s |
| 4 | `c6866d0` | 9.96 s (9.69–10.20) | 1,221 MiB | 13.5 s |
| 8 | `a42b6ba` | 22.38 s (22.20–22.49) | 2,257 MiB | 29.3 s |
| 8 | `c6866d0` | 28.43 s (25.05–28.54) | 2,364 MiB | 36.1 s |

The `a42b6ba` build reproduces its published figures here (1.15 s, 8.09 s and
22.1 s on 2026-12-02), so the host setting of this session did not slow
ironbgpd; the newer build did.

On 2026-12-22, on a quiet host, `c6866d0` used 31.1 s of CPU at eight peers
rather than 36.1 s, so most of this difference came from how `c6866d0` ran on
the busy host, not from the build alone (see [Findings](#findings)).

## Earlier results (2026-12-02)

Measured 2026-12-02 with ironbgpd at `a42b6ba`, on the same machine with the
harness unpinned (all 32 hardware threads) and the host otherwise idle. Kept
for comparison; the [current results](#results) supersede them.

### Findings (2026-12-02)

- **One peer: ironbgpd converges fastest.** 1.15 s for one collector peer's
  full table against BIRD's 1.49 s, GoBGP's 3.01 s and FRR's 6.50 s (35.6 s at
  FRR's defaults, see below).
- **Four peers: GoBGP and ironbgpd are level.** 7.94 s and 8.09 s, with
  overlapping ranges; GoBGP spends 121 s of CPU on it, ironbgpd 11.5 s. BIRD
  takes 10.6 s.
- **Eight peers: GoBGP converges fastest, by using many cores.** 17.6 s against
  ironbgpd's 22.1 s, BIRD's 35.0 s and FRR's 35.5 s, but with 273 s of CPU
  (about 15 cores' worth) and 6.5 GB of memory.
- **ironbgpd uses the least CPU at every size** — 1.2 s, 11.5 s and 29.4 s
  for 1, 4 and 8 peers, against BIRD's 1.7 / 13.9 / 45.2 s.
- **BIRD 3 uses the least memory at every size**: 401 MiB, 843 MiB and 1.44 GB,
  15–36 % less than ironbgpd (473 MiB, 1.28 GB, 2.26 GB). FRR and GoBGP use
  1.8 to 2.9 times ironbgpd's.
- **FRR's default input-queue flow control dominates its time.** With the
  default `bgp input-queue-limit` of 10,000 messages, FRR stops reading a peer
  while the queue is full and, in every run here, resumed only about 28 s after
  the queue had drained. With the limit raised, the same build converges in
  6.5 / 17.7 / 35.5 s instead of 35.6 / 45.9 / 63.2 s. Both are reported.
- **ironbgpd depends on the CPU's power profile far more than BIRD does.**
  Under a balanced profile (governor `powersave`, EPP `balance_performance`)
  ironbgpd took 2.81 s for one peer, 2.4 times as long, while BIRD's time
  did not change (1.41 s). These results are with the CPU at `performance`;
  issue #357 tracks the difference.

The comparison covers taking routes in. It does not measure advertising them.
When these runs were made ironbgpd could not send a full table to a peer
(issue #281); it can since #379, #386 and #411, but this harness has not been
re-run to compare outbound. The `capacity` harness measures sending originated
routes ([`tools/ironbgp-stress/results/`](../ironbgp-stress/results/README.md)).

### Results (2026-12-02)

Medians of 3 runs (range in brackets); every requested run completed, and
every run started with the CPU cooled (see Method). "Converge" is from the
first UPDATE written until a poll of the daemon's own table shows every peer's
sentinel route. Memory is the BGP process's peak resident set (`VmHWM`); CPU is
its user plus system time during the run.

| Peers | Daemon | Converge | Peak RSS | CPU |
|---|---|---|---|---|
| 1 | **ironbgpd** | **1.15 s** (1.12–1.19) | 473 MiB | **1.2 s** |
| 1 | BIRD 3.4.1 | 1.49 s (1.37–1.53) | **401 MiB** | 1.7 s |
| 1 | FRR 10.7.1, input-queue-limit 1000000 | 6.50 s (6.42–6.51) | 1,033 MiB | 6.7 s |
| 1 | FRR 10.7.1, defaults | 35.6 s (35.3–35.8) | 1,031 MiB | 7.5 s |
| 1 | GoBGP 4.12.0 | 3.01 s (2.98–3.08) | 989 MiB | 22.6 s |
| 4 | ironbgpd | 8.09 s (7.66–8.10) | 1,283 MiB | **11.5 s** |
| 4 | BIRD 3.4.1 | 10.58 s (9.58–11.16) | **843 MiB** | 13.9 s |
| 4 | FRR 10.7.1, input-queue-limit 1000000 | 17.7 s (17.3–17.8) | 2,309 MiB | 17.8 s |
| 4 | FRR 10.7.1, defaults | 45.9 s (45.8–46.4) | 2,303 MiB | 21.0 s |
| 4 | **GoBGP 4.12.0** | **7.94 s** (7.89–8.17) | 3,326 MiB | 121.0 s |
| 8 | ironbgpd | 22.1 s (22.0–22.4) | 2,260 MiB | **29.4 s** |
| 8 | BIRD 3.4.1 | 35.0 s (29.0–35.5) | **1,444 MiB** | 45.2 s |
| 8 | FRR 10.7.1, input-queue-limit 1000000 | 35.5 s (35.3–35.6) | 3,989 MiB | 35.6 s |
| 8 | FRR 10.7.1, defaults | 63.2 s (62.0–63.2) | 3,982 MiB | 41.7 s |
| 8 | **GoBGP 4.12.0** | **17.6 s** (17.6–17.8) | 6,540 MiB | 272.6 s |

FRR's zebra peaked at 7–8 MiB in every run (BGP routes are not passed to it,
see below) and is not included.

## Method

### Workload change (2026-12-22)

Until 2026-12-22 the peers replayed each path exactly as the collector
recorded it, so its leftmost AS was the collector peer's, not the simulated
peer's. RFC 4271 §6.3 lets a receiver check that the leftmost AS is the
sending peer's ("MAY check"; RFC 7606 §7.2 makes the reaction
treat-as-withdraw). FRR and OpenBGPD make the check by default and had it
turned off; Holo 0.9.0 always makes it, with no setting
(`holo-bgp/src/packet/attribute.rs`), and dropped every replayed route.

Since then each peer prepends its own AS to every path, as RFC 4271 §5.1.2 b
says a real eBGP neighbour does (`src/bin/headtohead/aspath.rs`), and the
harness refuses to start if any route of a peer does not begin with that
peer's AS. Every daemon runs with its default first-AS check. Every path is
one AS longer than before (4 more octets per UPDATE's `AS_PATH`, and one more
AS in each best-path comparison), so **results before this change are not
strictly comparable** with results after it. The 2026-12-22 runs were the
last without the prepend; those of 2026-12-24 have it.

**Input.** RIPE RIS rrc00 `latest-bview.gz` of 2026-07-12 16:00 UTC (SHA-256
prefix `fccd1adb0aeff2a0`), 1,131,289 IPv4 prefixes. Peer `i` replays the
table of the collector peer with the `i`-th most IPv4 routes in the dump: every
RIB entry carrying that peer's Peer Index (RFC 6396 §4.3.4), and nothing for
the prefixes that peer has no route for. Each simulated peer prepends its own
AS to every path, as a real eBGP neighbour does (RFC 4271 §5.1.2 b; see
[the workload change](#workload-change-2026-12-22)). Each simulated peer is thus one real
collector peer, and best-path selection sees real differences in AS path,
ORIGIN, MED and next hop. The UPDATEs are built once, before any daemon
starts, and the same bytes go to every daemon.

**Peers.** The simulated peers of `ironbgp-loadtest`, one TCP session each
from 127.0.0.2, 127.0.0.3, … (AS 65101, 65102, …), all writing at once, each
followed by End-of-RIB and a sentinel route `198.18.<i>.1/32` (RFC 2544
benchmarking space, not in the table). Each daemon applies one peer's UPDATEs in
order, so once every sentinel is in its table, it has taken in every route.

**Cool-down.** Before every run the harness waits at least 30 s, then until
the CPU package temperature (`x86_pkg_temp`) is within 5 °C of the idle
temperature it read at startup (at most 300 s), so a daemon does not start on
a CPU still hot from the multi-core run before it. Every run here started
within that margin.

**Completion.** Polled every 100 ms with one exact lookup per sentinel —
`birdc show route <p>`, `vtysh -c 'show bgp ipv4 unicast <p>'`,
`gobgp global rib <p>` (GoBGP and RustyBGP), `bgpctl show rib <p>`, and
ironbgpd's `GetBestRoute` over gRPC — so the poll itself does not walk the
table. Holo has no such lookup: asked for one route by its key, holod
searches its Loc-RIB in order (`lookup_list_entry` in
`holo-northbound/src/state.rs`). For Holo the harness therefore reads only the
table size (`total-prefixes`, a count holod keeps) until the peers have sent
everything and the size has held between two polls, and only then looks up
the sentinels in the Loc-RIB (keyed by prefix, origin and path ID); if a
lookup misses, it waits for the size to hold again. Holo's completion time thus includes up to one extra poll
interval, and the last lookups add their own cost to its CPU figure. The first version of this harness used
table-walking queries (`where` filters, `longer-prefixes`), which slowed BIRD
by about 0.8 s and added about 150 MiB to its peak at one peer; those numbers
were discarded. Resolution is the poll interval plus a `docker exec`, roughly
0.1–0.2 s.

A run counts only if, once converged, the daemon's table ("Best routes")
holds at least 99 % of the distinct prefixes sent, sentinels included. The
daemons' RFC differences keep them under 0.01 % apart (below); a daemon far
under has discarded the workload, and its sentinels' quick arrival says
nothing about taking in a table. Such a run is listed as failed with the two
counts.

**Configuration**, matched as far as each daemon allows (the generated configs
are in `target/headtohead/<daemon>-<peers>p-run<n>/` after a run, with each
daemon's log):

- Listen on the host's primary address, port 1179; peers connect to it from
  their loopback addresses, so traffic stays on the host. Holo listens on
  port 179 on all addresses: its port is not configurable (`BGP_PORT` in
  `holo-bgp/src/network.rs`). Not 127.0.0.1: FRR's
  zebra does not track loopback addresses, and bgpd then refuses the session
  ("No path to specified Neighbor").
- Passive sessions, eBGP multihop (BIRD `multihop`, FRR `ebgp-multihop 2`,
  GoBGP and RustyBGP `ebgp-multihop`, OpenBGPD `multihop 2`, Holo
  `transport ebgp-multihop`), import everything, export nothing (OpenBGPD
  `export none`).
- No kernel route installation: ironbgpd `fib_install = false`; BIRD has no
  kernel export; FRR `bgp no-rib`; GoBGP does not install routes; OpenBGPD
  `fib-update no`; RustyBGP installs only with a `zebra` section, which is
  not configured. Holo has no such setting: it installs every best route
  through netlink and turns IP forwarding on at startup
  (`holo-routing/src/rib.rs`, `lib.rs`). Its container runs with Docker's
  default capabilities, without `NET_ADMIN` (dropped explicitly) and with
  `/proc/sys` read-only, so in the host's network namespace each attempt
  fails and nothing on the host changes; holod still builds and sends one
  netlink request per best route. Its log filter
  (`RUST_LOG=holo=warn,holo_routing::netlink=off`) leaves out the one error
  line each failed installation would write; everything else at warning and
  above is kept, as for BIRD.
- Next hops resolvable through the host's default route: BIRD learns the
  kernel table (`protocol kernel { learn; ... export none; }`), FRR uses
  `ip nht resolve-via-default`, OpenBGPD `nexthop qualify via default` (by
  default only static and IGP routes qualify), GoBGP and RustyBGP do not
  check, ironbgpd reads the kernel table. Holo resolves next hops only
  through its own RIB, which does not learn the kernel's routes, so it is
  given a static default route to a blackhole (`static-routes ipv4 route
  0.0.0.0/0 next-hop special-next-hop blackhole`) in place of the host's.
- The first-AS check (RFC 4271 §6.3) stays at each daemon's default: on for
  FRR (`enforce-first-as`), OpenBGPD (`enforce neighbor-as`) and Holo, off
  for the others. The peers' paths start with their own AS, so it passes.
- OpenBGPD: `allow from any`, since its filter default is deny. Its own
  route-collector setup (`rde rib ... no evaluate`) turns route selection
  off; it is not used, because every other daemon here selects best routes.
- RustyBGP reads GoBGP's configuration format and runs from GoBGP's file
  unchanged; GoBGP's CLI queries it over the same gRPC API.
- Holo takes its configuration over its northbound interface, not from a
  file at startup: once holod answers, `holo-cli --file` commits the
  generated configuration (YANG `ietf-routing`, `ietf-bgp`), and a line it
  rejects fails the run. holod's gRPC listens on 127.0.0.1 only and its
  gNMI server is off (`holod.toml`).
- FRR runs with `CAP_NET_ADMIN` and `CAP_SYS_ADMIN`, without which its daemons
  do not start. The host's routing tables, rules and forwarding settings were
  compared before and after every session and did not change.
- Everything else at defaults, except FRR's input-queue limit in the rows
  that say so.
- "Best routes" counts best routes for ironbgpd, BIRD, FRR, GoBGP and
  RustyBGP. For OpenBGPD and Holo it counts destinations holding any route
  (`bgpctl show rib memory`, Holo's `total-prefixes`): neither reports a
  count of best routes without walking the table.

**Environment.** Intel Core i9-13900K (32 threads), 125 GiB RAM, Pop!_OS 24.04,
Linux 7.2.15, Docker 29.10.2 (29.10.1 before 2026-12-22), system76-power profile Performance (cpufreq
governor `performance`, EPP `performance`; the harness prints both in its
report). BIRD, FRR and GoBGP run in Docker with host networking; ironbgpd
runs natively. Memory and CPU are read from `/proc/<pid>` of the BGP process in
each case (`bird`, `bgpd`, `gobgpd`, `rustybgpd`, `holod`, `ironbgpd`), so the
container adds nothing to them. OpenBGPD runs as several `bgpd` processes
(parent, session engine, route decision engine, RTR); their peaks and CPU
times are summed, which overstates its peak by whatever the processes'
peaks do not coincide. The process is the one the run started — the spawned
ironbgpd, or the named process descended from the run's container — never a
same-named process elsewhere on the host. ironbgpd is this repository at
`5c71cc0` for the 2026-12-22 results, `c6866d0` for the 2026-12-11 ones and
`a42b6ba` for the 2026-12-02 ones
(release build, jemalloc, rustc 1.99.0).

**Placement (2026-12-11 and 2026-12-22).** The host is shared with other work, which runs on
hardware threads 16–31 (the E-cores). The harness, ironbgpd and every
container were confined to threads 0–15 (the eight P-cores with their
hyperthreads): the harness and ironbgpd with `taskset -c 0-15`, the containers
with `docker run --cpuset-cpus=0-15`, added by a wrapper on `PATH`, so the
harness itself was unchanged. Each session held the lab's benchmark lock, so
no other measurement overlapped it. On 2026-12-22 the host was quiet: at the
start of every step the 1-minute load average was 0.8–2.0, and each step
waited for it to fall below 2. The 2026-12-02 runs used all 32 threads on an
otherwise idle host.

**Versions.** The current releases on 2026-12-01: BIRD 3.4.1 built from the
release tarball (`headtohead/Dockerfile.bird`, default options), FRR 10.7.1
from FRR's own image `quay.io/frrouting/frr:10.7.1`, GoBGP 4.12.0 release
binary (`tools/ironbgp-e2e/Dockerfile` with `GOBGP_VERSION=4.12.0`). The e2e
suite's images are older Debian packages and were not used. The same versions
ran on 2026-12-11; the BIRD and GoBGP images were rebuilt from the same
Dockerfiles that day (image IDs `7b360ba902fa` and `34e6ed8c7f8b`), and FRR's
image is the same (`e995beaa50fd`). On 2026-12-22 the BIRD and GoBGP images
were rebuilt again from the same Dockerfiles (`c380ecebff0c` and
`1084d7dabdc2`), and FRR's image is still `e995beaa50fd`.

Added 2026-12-22, each the latest stable release that day:

| Daemon | Version | Source | Image |
|---|---|---|---|
| OpenBGPD (portable) | 9.3 | release tarball <https://cdn.openbsd.org/pub/OpenBSD/OpenBGPD/openbgpd-9.3.tar.gz>, SHA-256 checked | `headtohead/Dockerfile.openbgpd`, Debian bookworm, default options, with `libmnl` for kernel route reads |
| RustyBGP | 0.2.0 | release binary <https://github.com/osrg/rustybgp/releases/tag/v0.2.0>, SHA-256 pinned (none is published) | `headtohead/Dockerfile.rustybgp`, with GoBGP 4.12.0's CLI |
| Holo | 0.9.0 | tag `v0.9.0` (`947daeb`) of <https://github.com/holo-routing/holo>, built with Holo's own steps | `headtohead/Dockerfile.holo` |
| holo-cli | commit `6cffb9c` | <https://github.com/holo-routing/holo-cli> | same image |

Holo publishes no image of 0.9.0 (its registry has 0.8.0 and `latest`), so
holod is built from the tag. holo-cli's last release, 0.5.0 (2025-04),
predates holod 0.9.0's API; it is pinned to the commit merged the same day as
holod 0.9.0 (2026-02-21), the first with `show bgp`. ExaBGP is not in the
inbound comparison: it keeps no RIB to converge. It is in the outbound one
([below](#outbound-sending-a-table---mode-outbound)).

## Outbound: sending a table (`--mode outbound`)

How long each daemon takes to send N
routes it originates to one eBGP receiver, and what that costs: ironbgpd,
BIRD, FRR, GoBGP, OpenBGPD, ExaBGP and RustyBGP. Holo is left out of this
mode for now: its kernel installation of every route cannot be turned off,
and its outbound path has not been checked against this harness. It may be
added later.

**Results, 2026-12-24.** Medians of 3 runs, ironbgpd at `b25b0759`. "Send" is
from the session's establishment until the receiver holds every route.

| Routes | Daemon | Send | Peak RSS | CPU (send) | Load |
|---|---|---|---|---|---|
| 1,000,000 | **ironbgpd** | **0.89 s** (0.86–0.91) | **216 MiB** | **0.63 s** | 1.80 s |
| 1,000,000 | BIRD 3.4.1 | 0.96 s (0.94–0.97) | 554 MiB | 0.97 s | 4.18 s |
| 1,000,000 | RustyBGP 0.2.0 | 1.67 s (1.64–1.69) | 1,404 MiB | 0.93 s | 3.15 s |
| 1,000,000 | FRR 10.7.1 | 2.52 s (2.50–2.54) | 1,655 MiB | 1.09 s | 19.75 s |
| 1,000,000 | GoBGP 4.12.0 | 3.86 s (3.78–3.90) | 1,304 MiB | 9.19 s | 3.36 s |
| 1,000,000 | OpenBGPD 9.3 | not loaded in 15 minutes (2 runs) | | | |
| 1,000,000 | ExaBGP 5.0.15 | 148,699 routes sent in 15 minutes (1 run) | | | |
| 100,000 | ironbgpd | 0.15 s (0.09–0.18) | **40 MiB** | 0.06 s | 0.16 s |
| 100,000 | RustyBGP 0.2.0 | 0.16 s (0.12–0.20) | 148 MiB | 0.06 s | 0.32 s |
| 100,000 | BIRD 3.4.1 | 0.18 s (0.12–0.18) | 102 MiB | 0.05 s | 0.37 s |
| 100,000 | OpenBGPD 9.3 | 0.25 s (0.16–0.26) | 164 MiB | 0.05 s | 36.04 s |
| 100,000 | GoBGP 4.12.0 | 0.29 s (0.25–0.33) | 156 MiB | 0.33 s | 0.37 s |
| 100,000 | FRR 10.7.1 | 1.36 s (1.35–1.36) | 176 MiB | 0.12 s | 2.37 s |
| 100,000 | ExaBGP 5.0.15 | 45.76 s (39.92–46.57) | 216 MiB | 47.45 s | — |

- **The clock is coarse: 0.1–0.2 s** (one poll and one `docker exec`, below).
  ironbgpd and BIRD are level at 1,000,000 routes, and the first five are at
  100,000. The memory differences are far larger than the measurement's error.
- **Loads are not comparable** between daemons that take routes over an API and
  those that read a configuration (below). OpenBGPD's is its parsing of one
  `network` line per route, not its sending.
- **ironbgpd's load includes listing every route back**, which is how the
  harness checks that all of them are held. In a profile of 2,900,000 routes the
  same day the routes were in after about 2.6 s and the listing took another
  2.7 s. The CPU and time of its loads are overstated by about that share.
- ExaBGP's time may include part of its load.
- The set was run in parts: RustyBGP at 1,000,000 followed the others by some
  minutes, and OpenBGPD's second run and ExaBGP at 1,000,000 came last.

**Routes.** `capacity`'s base set (`tools/ironbgp-stress/src/shared/
workload.rs`, shared, not copied): of every 32 routes one is a /24 from
128.0.0.0 up and the rest /32 host routes from 16.0.0.0 up, ORIGIN IGP, no
communities, next hop the sender's own address on the session.

**Loading methods differ, as each daemon is used.** The sender is started
with its session to the receiver configured but not yet up, and given the N
routes the way it is normally given originated routes:

| Daemon | Loaded by |
|---|---|
| ironbgpd | gRPC `OriginateRoutes`, 10,000 routes a call (`--batch`) |
| GoBGP, RustyBGP | GoBGP's gRPC `AddPathStream`, 10,000 paths a message, as `capacity` loads GoBGP |
| ExaBGP | its process API: a helper process writes one `announce route <p> next-hop self` line per route to ExaBGP's input, as controllers drive it |
| BIRD | static configuration: one `route <p> blackhole;` per route in a `protocol static` |
| FRR | static configuration: one `network <p>` per route, `no bgp network import-check` |
| OpenBGPD | static configuration: one `network <p>` per route |

So "Load" is not one quantity: for the API-loaded daemons it runs from the
first call until the daemon's own table holds all N; for the
configuration-loaded ones, from the container's start (parsing included)
until then. ExaBGP has no load time: the harness has no query of what it
holds, so the receiver is started as soon as ExaBGP's process runs, and
ExaBGP may still be taking routes in from its helper while it sends. The
send times below start only once the load is complete, so they compare like
with like, except that ExaBGP's may include part of its load.

**Receiver.** BIRD 3.4.1 (the same image as inbound), at 127.0.0.2, AS
65101, connecting to the sender at the host's primary address, port 1179,
importing everything and exporting nothing. It starts only after the
sender's table is full. Its log records, with microsecond times
(`timeformat log "%s.%6f"`, `debug { states, events, packets }`), the
session's establishment, the first UPDATE and End-of-RIB.

**A send ends when the receiver holds every prefix**, measured at the
receiver, whether or not the sender sends End-of-RIB (RFC 4724 makes
End-of-RIB part of graceful restart, and GoBGP, for one, sends it only to a
peer that negotiated it). Timings, all from the receiver:

- Established → all routes: the headline figure. From the session's
  establishment in the receiver's log to the return of the first 100 ms
  poll of `birdc show protocols all dut` that shows N imported routes: an
  upper bound, within one poll and one `docker exec` (roughly 0.1–0.2 s).
- First UPDATE → all routes: the same, from the first UPDATE in the log.
- Established → End-of-RIB, from the log, where the sender sends it: a
  secondary figure, shown as "not sent" otherwise. BIRD stamps log lines
  with its event loop's time, so messages read in one loop pass share a
  time.
- Peak RSS (VmHWM) of the sender's processes, summed, and their CPU time
  during the load and during the send. For the senders loaded by
  configuration the load's CPU counts from process start, so parsing the
  configuration is in it; for the API-loaded ones, from just before the
  first call.

Every wait in the load (the API calls, a configuration-loaded sender's
first answer, its own table filling) is bounded by `--timeout-secs` from
the start of the load; a stalled call fails the run there. After the wait
for End-of-RIB the receiver is checked once more: still Established, still
exactly N routes, so a surplus that arrives after the first full poll fails
the run.

**Verdicts.** A run fails, with its cause, if the receiver holds more than
N routes, its session leaves Established, the sender's process exits, or
the receiver does not hold N within `--timeout-secs`. Once the count reaches
N, the receiver's table is read once (`birdc show route protocol dut`, after
the timing) and compared with the N prefixes sent: one missing, or one in
another's place, fails the run. A sender whose End-of-RIB arrives before its
last route (a poll launched after End-of-RIB still showed fewer than N) is
flagged in the table, not failed.

**Sender configuration.** One passive eBGP session to the receiver, eBGP
multihop where the daemon needs it for a non-connected neighbour, export
everything (the receiver sends nothing back), no kernel installation (ironbgpd
`fib_install = false`, FRR `bgp no-rib`, OpenBGPD `fib-update no`; BIRD,
GoBGP, RustyBGP and ExaBGP install nothing without further configuration).
Non-default settings:

- FRR `no bgp network import-check`: by default FRR announces a `network`
  only if the prefix is in its RIB; the originated prefixes are not.
- OpenBGPD `allow to any`: its filter default is deny.
- ExaBGP `exabgp_api_ack=false`: the helper writes its lines without
  reading ExaBGP's acknowledgement of each.
- GoBGP and RustyBGP run from the same file, at GoBGP's defaults: no
  graceful restart. GoBGP then sends no End-of-RIB (`getBestFromLocal`,
  `pkg/server/server.go`), so its End-of-RIB column reads "not sent"; its
  send is timed to its last prefix like every other.
- GoBGP and RustyBGP keep the default global import policy: GoBGP applies
  its global import policy to paths added over the API, so a reject would
  discard every originated route.
- FRR runs as configured for the inbound runs (`frr defaults traditional`).
  It waits its `coalesce-time` (1000 ms by default, "the time ... BGP will
  delay before deciding what peers can be put into an update-group
  together") before sending, which shows on small tables; it is not tuned.
- BIRD routes are `blackhole` static routes, the simplest that BIRD exports
  without a real next hop.

ExaBGP 5.0.15 is the latest stable release on 2026-12-22: the release
zipapp <https://github.com/Exa-Networks/exabgp/releases/tag/5.0.15>,
SHA-256 pinned, on Debian bookworm's Python (`headtohead/Dockerfile.exabgp`).

Results are written to `target/headtohead/outbound-results.md`.

## Reference scenarios (`--mode reference`)

Differential testing of behaviour, not speed (#669): the same scripted BGP
events into ironbgpd, BIRD, FRR and GoBGP, and what each sends on compared
with the outcome the RFCs fix. Run it with `just headtohead-reference`
(about 12 minutes).

**Setup.** Three eBGP senders and one receiver, all played by the harness,
around one fresh daemon per scenario. Each session is one hop over a Docker
network of its own, IPv4 transport, IPv4 and IPv6 unicast, no graceful
restart. ironbgpd runs in a container too (`--ironbgpd-image`).

**Verdict.** The receiver's table is read from the UPDATEs on the wire:
prefixes, ORIGIN, AS_PATH, MED, LOCAL_PREF, communities and every other
attribute except the next hop, which depends on the topology. The Partial bit
is compared only in the scenarios about it. Each
expectation comes from RFC text quoted beside it in
`src/bin/headtohead/reference/cases.rs`, never from what a daemon does.
After each step every sender announces a marker route, and the step counts
only once the markers have arrived and the outcome has held for a second. A
scenario in which no test route was seen fails. `reference-results.md` in the
work directory holds the table, and each scenario's directory holds the
configuration, the daemon's log and every UPDATE in hexadecimal.

**Reading a difference.** It is a prompt to read the RFC, not a verdict. The
command exits 1 if ironbgpd differs, a control is missed or something could
not run; another daemon's difference is only reported.

**Scenarios.** RFC 4271 §9.1.2.2's tie-breakers, one each; withdraw with and
without a fallback; a peer flap; routes announced in one UPDATE and then
changed, replaced and withdrawn one at a time (a daemon may store their
attributes once, ADR-113); the Partial bit of attributes passed on (RFC 4271
§5); export policy that rewrites communities; and
RFC 7606's reactions to malformed attributes. The tie-breaker routes arrive in
both orders. Ten negative controls (a wrong expectation or an altered event
stream) run every time and must be reported as differences.

**Settings that bring a daemon to the RFC's behaviour**, or let it run:

| Daemon | Setting | Without it |
|---|---|---|
| FRR | `bgp bestpath compare-routerid` | keeps the external route already selected (RFC 5004) and never compares identifiers |
| GoBGP | `external-compare-router-id = true` | prefers the older external route and never compares identifiers; it leaves a best route that is announced again as an equal |
| GoBGP | `treat-as-withdraw = true` per neighbour | nothing changed: with `false`, 4.12.0 gave the same result in every malformed-attribute scenario; set to state the intent |
| FRR | `no bgp ebgp-requires-policy` | sends and accepts nothing without a policy (RFC 8212) |
| ironbgpd | `import_default` and `export_default` `"accept"` | the same (RFC 8212) |
| ironbgpd | `local_ipv6` | no IPv6 next hop for a session over IPv4 |

BIRD needs none. ironbgpd has no setting for policy terms, so the policy
scenarios do not run on it.

**Results, 2026-12-23**, one run, ironbgpd at `72cdd602`, 53 scenarios and 8
controls per daemon. Every control a daemon could run was caught. ironbgpd
could not run the two policy scenarios or their control.

| Daemon | Matches | Differs |
|---|---|---|
| ironbgpd | 51 | 0 |
| BIRD 3.4.1 | 53 | 0 |
| FRR 10.7.1 | 53 | 0 |
| GoBGP 4.12.0 | 46 | 7 |

- **ironbgpd: none now.** An earlier run the same day, at `f21f055`, differed
  in three best-path scenarios: ironbgpd preferred the older of two equal
  external routes, a step RFC 4271 §9.1.2.2 does not have. #73 removed it. The
  other daemons' results were the same in both runs.
- **GoBGP, LOCAL_PREF, ORIGINATOR_ID and CLUSTER_LIST of length 3 from an
  external peer, IPv4 and IPv6** (six): it withdraws the route where RFC 7606
  §7.5, §7.9 and §7.10 say to discard the attribute.
- **GoBGP, a last attribute that overruns the attributes, IPv4** (one): it
  logs "treated as withdraw", but the receiver keeps the earlier route
  (RFC 7606 §4).

**Results, 2026-12-24**, one run, on a busy host, ironbgpd at `b25b0759`, 56
scenarios and 9 controls per daemon: those above and the three `shared
attributes` scenarios with their control. ironbgpd matched the 54 it can run,
BIRD and FRR all 56, and GoBGP 49, with the same seven differences. Every
control a daemon could run was caught.

The two Partial bit scenarios and their control are newer still, and were run on
their own the same day:

| Daemon | Set by an earlier AS, kept | Set on an unrecognised attribute |
|---|---|---|
| ironbgpd with #511 (`92820276`) | matches | matches |
| ironbgpd without it (`b25b0759`) | **differs** | matches |
| BIRD 3.4.1 | matches | matches |
| FRR 10.7.1 | **differs** | matches |
| GoBGP 4.12.0 | matches | matches |

- **FRR, and ironbgpd before #511:** AGGREGATOR, COMMUNITIES, Extended
  Communities and Large Communities that arrive with the bit set are sent on
  without it. RFC 4271 §5: "it MUST NOT be set back to 0 by the current AS".

**Not covered:** graceful restart, iBGP and interior cost, the AFI/SAFI
disable reaction (RFC 7606 §7.11), the value of the next hop, and timing.

## Caveats

- One machine, one dump, loopback transport. Absolute numbers will differ
  elsewhere; the comparison is the point.
- No kernel installation and no policy beyond accept-all. Daemons that are
  slower here may be faster at other work (FIB programming, policy).
- ironbgpd's event loop runs on one core; BIRD 3 and GoBGP spread work
  across threads (at eight peers GoBGP averaged more than 10 of the 16
  threads it was given on 2026-12-22, about 11 on 2026-12-11, and about 15 of
  32 on 2026-12-02). On a machine
  with fewer cores, GoBGP's lead at eight peers would shrink.
- **2026-12-24 is the first date with the AS prepend** (see
  [the workload change](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/HEADTOHEAD.md#workload-change-2026-12-22)): every path is one AS
  longer than on the earlier dates.
- **The dates are not measured alike.**
  - On 2026-12-11 and 2026-12-22 the daemons had 16 hardware threads, not 32.
  - On 2026-12-11 the host carried other work on its remaining cores
    (1-minute load average 2.8–16 during the runs). That other work shares
    the CPU's power budget, caches and memory bandwidth. On 2026-12-02 the
    host was idle, and on 2026-12-22 and 2026-12-24 it was quiet (a desktop
    session and a browser; load average 0.7–2.5 when sampled).
  - BIRD and GoBGP did not change between the dates, yet their medians moved
    by up to a few seconds, most at eight peers.
  - ironbgpd's own comparisons are made within one session for this reason
    (above).
- **2026-12-22 and 2026-12-24 are one session of 3 runs** per daemon and peer count, not two
  pooled sessions as on 2026-12-11; FRR ran in a session of its own. BIRD's
  range at four and eight peers is wide within that one session.
- The CPU ran at its `performance` setting. Under a power-saving or balanced
  profile ironbgpd is much slower (above, and issue #357); BIRD is not, and
  GoBGP less so (4.05 s against 3.01 s at one peer). On such a machine the
  one-peer ranking changes: BIRD 1.41 s, ironbgpd 2.81 s. These figures are
  from 2026-12-02 and were not re-measured.
- FRR's default result is real out-of-the-box behaviour, but the stall is in
  its read flow control, not its route processing; the tuned rows show the
  latter. Other FRR settings were not explored.
- BIRD 2.x, still widely deployed, was not tested.
- Holo is configured as closely as it allows, with three differences the others do not have: it
  attempts (and fails) a kernel installation for every best route, it
  listens on port 179, and its completion check waits for its table size to
  hold before looking up the sentinels (see Method).

## Reproduce

```bash
curl -O https://data.ris.ripe.net/rrc00/latest-bview.gz
just headtohead ./latest-bview.gz --peers 1,4,8 --runs 3
just headtohead ./latest-bview.gz --daemons frr --frr-input-queue-limit 1000000
just headtohead ./latest-bview.gz --daemons openbgpd,rustybgp,holo
# A quick check that every daemon runs, not a measurement:
just headtohead ./latest-bview.gz --peers 1 --runs 1 --routes-per-peer 20000 --cooldown-secs 0
just headtohead-outbound --routes 100000,1000000 --runs 3
# A quick check that every sender runs, not a measurement:
just headtohead-outbound --routes 20000 --runs 1 --cooldown-secs 0
just headtohead-reference
just headtohead-reference --scenario 'best path' --daemons ironbgpd,bird
```

Results are printed and written to `target/headtohead/results.md`. A run that
fails (a daemon that does not start, a send error, a daemon process that
exits during the run, no convergence within `--timeout-secs`, a container
Docker does not remove within 30 s) is listed there with its error, the "Runs" column counts only the successful runs a
median covers, and the command exits 1.
