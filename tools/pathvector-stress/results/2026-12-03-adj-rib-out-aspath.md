# 2026-12-03: shared exported AS_PATH and pre-sized Adj-RIB-Out, 3M routes

Memory of `main` against the change that shares the exported `AS_PATH` inside
the Adj-RIB-Out and pre-sizes it for the initial dump (P2 and P9 of the 3M
memory profile, [#281](https://github.com/dbrucknr/pathvector/issues/281)).
It answers one question: how much do steady-state and peak RSS drop at 3M
routes with 1 and 2 receivers? Medians of 2 runs, range in `[min–max]`. The
runs were interleaved: main, branch, main, branch, and so on. The rows are
also in [`capacity.csv`](capacity.csv), with `date` 2026-12-03.

## Run context

| | |
|---|---|
| Date | 2026-12-03 local (2026-12-04 00:25–01:05 UTC) |
| `main` daemon | `5e34e4fc13d9ee37a4ed1c5a444c5dff7173b610` |
| Branch daemon | `5ce03ff` (`5e34e4f` plus this change only) |
| Harness | the `capacity` binary from `a20100b` (the branch merged with `main` at `642c6ae`; the harness is unchanged from `5e34e4f`), used for both daemons with `--pathvectord-bin` |
| Build | release profile, jemalloc, rustc 1.99.0 (b940084d7 2026-09-28), no features |
| BIRD (receivers) | 3.4.1, image `h2h-bird:3.4.1` |
| CPU | Intel Core i9-13900K, 32 threads; governor `performance` |
| RAM | 125.6 GiB |
| Kernel / OS | Linux 7.2.15; Pop!_OS 24.04 LTS |
| Docker | 29.10.1 |
| Other load on the host | 1-minute load average at the start of each run 0.2–1.8. No other capacity containers were running. Other agents' runs were serialised behind the same lock. |

## Settings

Harness defaults apply: 4,096-octet messages (no Extended Messages), one
attribute set, and 10,000 routes per `OriginateRoutes` call. Phases:
`originate`, `advertise` and `reset`. Each invocation ran one run:

```bash
cargo build --release -p pathvectord -p pathvector-stress
./target/release/capacity --daemons pathvectord --pathvectord-bin <main|branch binary> \
  --receivers <1|2> --scales 3000000 --runs 1 --phases advertise,reset --pause-secs 5 \
  --work-dir <dir>
```

Each run passed every check: N routes at each receiver after the dump; after
the reset, N routes again, with the other receiver undisturbed. No run failed.

## Results (MiB; RSS is `VmRSS`, peaks are `VmHWM`)

The columns:

- **Steady** is RSS 2 s after every receiver holds N.
- **Dump peak** is `VmHWM` at that moment.
- **After reset** is RSS at the end of the run.
- **Run peak** is `VmHWM` at the end of the run, so it includes the reset of receiver 0.

| Peers | Daemon | Originated | Steady | Dump peak | After reset | Run peak |
|---|---|---|---|---|---|---|
| 1 | main | 1,627.1 | 2,745.3 [2,745.0–2,745.6] | 2,762.5 [2,757.6–2,767.4] | 2,964.7 [2,753.8–3,175.7] | 3,302.4 [3,286.6–3,318.2] |
| 1 | branch | 1,627.0 | **2,190.3** [2,187.8–2,192.8] | **2,207.1** [2,204.4–2,209.9] | **2,186.8** [2,179.1–2,194.5] | **2,245.6** [2,245.1–2,246.0] |
| 1 | change | 0 | **−555** (−20%) | **−555** | −778 | **−1,057** (−32%) |
| 2 | main | 1,630.8 | 3,784.4 [3,779.2–3,789.5] | 3,847.0 [3,834.6–3,859.4] | 4,065.5 [3,791.4–4,339.6] | 4,110.2 [3,859.4–4,361.1] |
| 2 | branch | 1,627.2 | **2,704.8** [2,702.3–2,707.4] | **2,757.3** [2,756.2–2,758.5] | **2,715.5** [2,712.5–2,718.6] | **2,761.2** [2,758.5–2,763.8] |
| 2 | change | 0 | **−1,080** (−29%) | **−1,090** | −1,350 | **−1,349** (−33%) |

- **Steady state.** The per-peer cost (steady minus originated) falls from
  1,118 to 563 MiB, about 390 to 197 B per route. That is 555 MiB per peer,
  as the profile predicted for P2 alone (526 MiB of heap, 580 MiB of RSS).
  Origination is unchanged, as expected: the change touches only the
  Adj-RIB-Out.
- **Reset.** On `main`, the session reset left RSS up to 430 MiB (1 peer) and
  550 MiB (2 peers) above steady, and raised the run's peak by about 540 MiB
  over the dump peak. On the branch, RSS after the reset is within 15 MiB of
  steady, and the run peak is within 40 MiB of the dump peak.
- **What is not separated.** These runs measure P2 and P9 together. In both
  builds the dump peak is only 17–60 MiB above steady, so the rehash
  transient P9 removes is not visible there in RSS. Freed old tables go back
  to jemalloc and are reused. Some of the reset improvement is P2's smaller
  table, and some is the table being reserved after the old one is freed.
  There is no run of each change alone.
- **Timing.** These runs were not set up to measure time. Dump and reset
  times are about the same: 1 peer 5.43 s on `main` against 5.13 s on the
  branch; 2 peers 10.06 against 10.96 s [10.05–11.87].

## Raw data

The work directories (harness console output, `results.md`, daemon and BIRD
logs) and per-run `uptime` are not committed. Their figures are summarised
above.
