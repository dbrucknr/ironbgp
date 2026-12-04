# 2026-12-03: originated attribute sets interned (ADR-025), main against branch

This run measures the memory saved by interning originated `RareAttrs` (ADR-025,
PR [#388](https://github.com/dbrucknr/pathvector/pull/388)). It is the deployment's
shape: one eBGP receiver, 4,096-octet messages, one attribute set. The per-scenario
medians are also in [`capacity.csv`](capacity.csv), with `date` 2026-12-03 and
scenarios `P1-*`.

## Run context

| | |
|---|---|
| Date | 2026-12-03 (logs in UTC, 2026-12-04 00:23–01:03) |
| pathvectord, main | `5e34e4fc13d9ee37a4ed1c5a444c5dff7173b610` (`main` when the branch started) |
| pathvectord, branch | `5a990d8` (`claude/mem-intern-origination`: `5e34e4f` + the interning commit). The PR head `7ef5c57` also merges a later `main` (#383, restart timing), which does not touch origination or memory; it was not measured |
| Harness | `capacity` built at `5a990d8` (harness unchanged from `main`). The `Run context:` line printed `7ef5c57`, the checkout it ran in; the daemon was chosen with `--pathvectord-bin` |
| Build | release profile, jemalloc, no features, rustc 1.99.0 (b940084d7 2026-09-28) |
| GoBGP | not used |
| BIRD (receiver) | 3.4.1, image `h2h-bird:3.4.1` |
| Host | Intel Core i9-13900K, 32 threads; 125.6 GiB RAM; Linux 7.2.15; Pop!_OS 24.04 LTS; Docker 29.10.1. Governor and EPP not recorded |
| Other load | other agents' builds and benchmarks on the host; every run held the shared benchmark lock, so no other harness ran at the same time. 1-minute load average 0.3–1.2 at the start and end of every run |

## Settings and commands

Routes, workload, receivers and pass criteria are as in the
[2026-12-02 report](2026-12-02-capacity-3m.md#settings): `/32`s with every 32nd a
`/24`, one community, 10,000 routes per `OriginateRoutes`, a BIRD receiver, no
Extended Messages, and `--timeout-secs` 600. Phases were advertise and reset.
Main and branch runs were interleaved: main r1, branch r1, main r2, branch r2, first at
3M and then at 1M. There were 2 runs per point, and the medians are means of 2.

```bash
capacity --daemons pathvectord --scales <3000000|1000000> --runs 1 --receivers 1 \
  --phases advertise,reset --pause-secs 5 --work-dir <dir> --pathvectord-bin <main|branch binary>
```

## Results (RSS in MiB, `VmRSS`; run 1 / run 2)

| Routes | Build | after originate | bytes/route | after dump (+2 s) | peak to dump | after reset | whole-run peak |
|---|---|---|---|---|---|---|---|
| 3M | main | 1,626.7 / 1,626.6 | 563.0 / 563.0 | 2,730.7 / 2,747.8 | 2,749.3 / 2,767.0 | 2,720.6 / 2,756.8 | 2,801.1 / 3,292.2 |
| 3M | branch | 1,032.2 / 1,024.8 | 355.4 / 352.7 | 2,142.2 / 2,131.1 | 2,174.8 / 2,143.4 | 2,656.7 / 2,421.4 | 2,711.1 / 2,693.0 |
| 1M | main | 577.4 / 577.8 | 588.7 / 589.1 | 1,052.3 / 1,048.0 | 1,084.7 / 1,084.2 | 1,238.6 / 1,241.5 | 1,298.2 / 1,296.8 |
| 1M | branch | 387.0 / 377.6 | 389.3 / 379.4 | 849.7 / 842.0 | 883.2 / 881.4 | 851.1 / 842.7 | 904.3 / 1,034.9 |

| Routes | Change (medians) | after originate | after dump |
|---|---|---|---|
| 3M | branch − main | **−598 MiB (−36.8%)**, 563 → 354 B/route | **−603 MiB (−22.0%)** |
| 1M | branch − main | **−195 MiB (−33.8%)**, 589 → 384 B/route | **−204 MiB (−19.5%)** |

- **Steady state.** "After dump" is read 2 s after the receiver is full. The
  2026-12-03 memory profile found the same RSS 20 s later at both scales (release build),
  so it is taken as the steady state.
- **The saving matches the profile.** That profile predicted 208 B per route (595 MiB at
  3M) and measured −594 MiB of heap and −643 MiB of RSS for its prototype.
- **After a reset and peaks.** The old Adj-RIB-Out is freed and a new one built, and
  jemalloc keeps the freed pages until it next allocates (profile §5). The spread between
  runs is wide on both builds (main 3M peak 2,801 against 3,292). These columns are not
  evidence either way.
- **Timings and wire.** Origination and dump times are unchanged within noise: 3M
  origination 4.9 s against 4.7 s, dump 5.43 s on every run. The UPDATE count and NLRI per
  UPDATE are equal: 3,697 and 811.7 at 3M (one main run sent 3,704), and 1,237 and 809.1
  at 1M.

## Failures

None. All 8 runs passed: the receiver held exactly N after the dump and again after the reset.

## Limits

- One attribute set, the best case. With k distinct sets, the saving is about
  k × 200 B smaller.
- No 2-receiver runs. Interning acts before the Adj-RIB-Out, so the saving does not
  depend on the peer count.
