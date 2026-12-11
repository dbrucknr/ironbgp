## 2026-12-11 (ironbgp-stress, ironbgp-loadtest results: published figures re-measured on `main` at `c6866d0`)

The capacity and head-to-head figures were re-measured on `main` at
`c6866d0`, after #504, #505, #507 and #510, with the same harnesses, receivers
and settings as the 2026-12-02 and 2026-12-04 runs. The measurement ran on
16 of the host's 32 threads, on a host shared with other work. The report is
`ironbgp-stress/results/2026-12-11-remeasure.md`. Its rows (`R-main`, `A2`,
`M29-1r`, `M29-2r`) are appended to `capacity.csv`, and
`ironbgp-loadtest/HEADTOHEAD.md` has the new results, with the 2026-12-02 ones
kept in a dated section.

- With one receiver at 3M, steady RSS fell from 1,102 to 853 MiB (IPv4) and
  from 1,285 to 1,080 MiB (IPv6). Origination to End-of-RIB fell from 7.5 to
  6.7 s and from 7.8 to 7.1 s. Both block-latency targets were met in every
  run, but the median block latency during a full send rose.
- With two receivers, a 3M table now reaches both in 6.3 s, using 941 MiB. On
  2026-12-02 that dump failed (#281), and on 2026-12-03 it needed 2,705 MiB.
  At 2.9M, a second receiver costs 85 MiB.
- Taking routes in from 4 and 8 peers costs 23–24 % more CPU than the
  2026-12-02 build, measured side by side in one session. The increase came in
  more than one step, and its cause is not identified.
- One receiver reset its session without a NOTIFICATION during an IPv6 3M
  dump. That was 1 run of 12, and its cause is not identified. Four runs lost a
  fixed harness port at start and were replaced.
