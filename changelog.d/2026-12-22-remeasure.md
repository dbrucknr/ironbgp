## 2026-12-22 (ironbgp-stress, ironbgp-loadtest results: published figures re-measured on `main` at `5c71cc0`, and a comparison with other open-source daemons)

The capacity and head-to-head figures were re-measured on `main` at
`5c71cc0`, after #713 and #714, with the same harnesses, receivers, settings
and placement as the 2026-12-11 run, on a quiet host. The report is
`ironbgp-stress/results/2026-12-22-remeasure.md`. Its rows (`R-main`, `A2`,
`M29-1r`, `M29-2r`) are appended to `capacity.csv`, and
`ironbgp-loadtest/HEADTOHEAD.md` has the new results, with the 2026-12-11 and
2026-12-02 ones kept in dated sections.

- With one receiver at 3M, steady RSS is unchanged (848 MiB IPv4, 1,089 MiB
  IPv6). Origination to End-of-RIB fell from 6.7 to 6.1 s (IPv4) and from 7.1
  to 6.4 s (IPv6). Both block-latency targets were met in every run.
- With two receivers, a 3M table reaches both in 4.1 s, against 6.3 s, using
  939 MiB. Part of this gain belongs to the quieter host: the unchanged GoBGP
  sent the same table about 15 % faster than on 2026-12-11.
- Taking routes in from 4 and 8 peers, `5c71cc0` uses 8–9 % less CPU than
  `c6866d0`, measured in one session. Most of the 23–24 % increase reported on
  2026-12-11 came from that day's busy host.
- The performance page opens with a comparison with BIRD 3.4.1, FRR 10.7.1
  and GoBGP 4.12.0, rendered from the report's "Compared with other
  open-source daemons" section. ironbgpd converges first at 1 and 4 peers and
  uses the least CPU at every peer count; GoBGP converges first at 8 peers,
  with 7 times the CPU; BIRD uses the least memory at every peer count. At 3M
  routes, ironbgpd sends the table to two receivers 4.7 times as fast as GoBGP.
