# Capacity results

Recorded runs of the [`capacity` harness](../README.md#capacity-origination-capacity-with-receiving-peers),
kept so that a later run (for example after a fix to
[#281](https://github.com/dbrucknr/ironbgp/issues/281)) can be compared
with an earlier one on the same terms.

| File | Contents |
|---|---|
| `YYYY-MM-DD-<slug>.md` | One report per run: context, commands, settings, results, failures and limits |
| [`capacity.csv`](capacity.csv) | One row per (run, scenario, daemon, route count), for comparison across runs |

Runs so far:

- [2026-12-02-capacity-3m.md](2026-12-02-capacity-3m.md): 100k–4M routes,
  ironbgpd against GoBGP 4.12, 1 and 2 BIRD receivers.
- [2026-12-03-adj-rib-out-aspath.md](2026-12-03-adj-rib-out-aspath.md): 3M
  routes, 1 and 2 receivers, memory of `main` against the shared exported
  `AS_PATH` and pre-sized Adj-RIB-Out.
- [2026-12-03-intern-originated-attrs.md](2026-12-03-intern-originated-attrs.md):
  1M and 3M routes, 1 receiver, `main` against originated attribute
  interning (ADR-025): −598 MiB after originating 3M.
- [2026-12-03-outbound-walk.md](2026-12-03-outbound-walk.md): #281 part 3
  (paced table walk) against #379, 220k–3M routes, 1 BIRD receiver, with
  changes during the dump and state-lock holds.
- [2026-12-04-capacity-ipv4-ipv6.md](2026-12-04-capacity-ipv4-ipv6.md): `main`
  after #429, IPv4 and IPv6 at 1M and 3M routes, 1 BIRD receiver, 3
  interleaved runs, block latency measured on the wire; a pre-#429 baseline
  once per point.
- [2026-12-11-remeasure.md](2026-12-11-remeasure.md): `main` at `c6866d0`
  (after #504, #505, #507 and #510), repeating the 2026-12-04 one-receiver
  matrix, 2026-12-02 matrix A at 1M and 3M, and 2.9M routes with 1 and 2
  receivers; with the inbound head-to-head and a same-session comparison of
  ironbgpd builds. Measured on threads 0–15 of a shared host.
- [2026-12-15-quiet-window.md](2026-12-15-quiet-window.md): `main` at `3f4d347`
  on a quiet host: a single change during a 2.9M-route load with the
  originated-route store on, the one-receiver 3M capacity rows for IPv4 and
  IPv6, and a 900 s churn soak used as a drift check.
- [2026-12-22-remeasure.md](2026-12-22-remeasure.md): `main` at `5c71cc0`
  (after #713 and #714), repeating the 2026-12-11 scenarios on a quiet host;
  with the inbound head-to-head, a same-session comparison with `c6866d0`,
  and a comparison with other open-source daemons.

## Adding a run

1. Run the harness (`just capacity ...`). It prints a `Run context:` line and
   writes it at the top of `results.md` in the work directory.
2. Add `YYYY-MM-DD-<slug>.md` here. Use the date of the run. Copy numbers
   from the harness output as printed; don't round them again.
3. Append one row per scenario to `capacity.csv`. Don't edit earlier rows. If
   you need a new column, add it at the end and leave it empty in older rows.
4. Don't commit the raw work directory (daemon logs, receiver traces, dhat
   profiles). Summarise what they show in the report.

Keep host names, user names and local paths out of these files: the
repository is public.

## Context every run must record

A number without its context can't be compared. Each report states, and
writes "not recorded" for anything it lacks:

- the ironbgpd commit the daemon was built from, and the harness commit if
  it differs, with any uncommitted changes;
- the build: profile, allocator, features (e.g. `dhat-heap`), rustc version;
- the GoBGP and BIRD versions (image tags);
- the host: CPU model and thread count, RAM, CPU frequency governor and EPP,
  kernel, OS, Docker version;
- the exact harness commands and flags;
- the settings that change the result: route counts, number of receivers,
  4,096-byte messages or RFC 8654 Extended Messages, `--sessions-first`,
  batch size, `connect_retry_time`, `graceful_restart_time`, `replay_timeout`;
- runs per point, and whether figures are medians;
- every failed run, with the issue it belongs to.

## Comparing runs

Check what changed between the two commits before reading a difference as a
daemon change. Two such changes so far:

- The 2026-12-02 run predates the corrected receiver verdicts (see
  [its re-check](2026-12-02-capacity-3m.md#verdicts-re-checked-after-the-oracle-fix));
  later runs are judged more strictly.
- Since #352, `OriginateRoutes` returns a result per route, so later
  origination times include building and sending that answer.

## CSV columns

Times are seconds, memory is MiB (`VmRSS`; peaks are `VmHWM`), and values are
the median over `runs`. An empty cell means the metric was not reached or not
measured.

| Column | Meaning |
|---|---|
| `date`, `daemon_commit`, `harness_commit`, `host` | Run context; the report has the rest |
| `scenario` | The matrix label used in the run's report |
| `tool` | `ironbgpd` or `gobgp` |
| `routes`, `peers`, `extended_messages`, `sessions_first`, `runs` | Settings |
| `originate_wall_s`, `originate_cpu_s` | API start until the daemon's own table holds N; daemon CPU |
| `rss_originated_mib`, `bytes_per_route_originated` | After origination; bytes per route exclude the empty-process baseline |
| `dump_s`, `dump_cpu_s` | Established until every receiver holds exactly N (with `sessions_first`: origination start until full) |
| `updates_per_peer`, `nlri_per_update` | From the daemon's counters, End-of-RIB excluded |
| `rss_after_dump_mib`, `peak_after_dump_mib`, `final_peak_mib` | RSS and peak after the dump; peak of the last process at the end of the run |
| `reset_s` | Receiver 0 restarts its session: new Established until N |
| `burst100k_announce_s`, `burst100k_withdraw_s` | On the full table, first API call until every receiver reflects 100k extra routes |
| `replay_until_full_s`, `replay_short_s`, `replay_min_count` | ironbgpd restart: process start until every receiver is full; how long a receiver held fewer than N (worst receiver); its lowest count |
| `outcome` | `pass`, `fail`, `partial` (some phases failed) or `control-ok` (a negative control failed as required) |
| `notes` | Why a row failed, with its issue |
| `chg_mid_count`, `chg_after_count` | change-during-dump: block and unblock calls made mid-dump and after the dump, summed over runs |
| `chg_api_p50_ms`, `chg_api_p99_ms`, `chg_api_max_ms` | Mid-dump calls: call start to response, milliseconds, pooled over runs (not medians) |
| `chg_vis_p50_ms`, `chg_vis_p99_ms`, `chg_vis_max_ms` | Mid-dump calls: call start until a receiver shows the change, every receiver pooled |
| `chg_vis_resolution_max_ms` | The most any of those visibility readings can be late |
| `chg_after_api_p50_ms`, `chg_after_vis_p50_ms` | The same for calls made after the dump ended (the control) |
| `lock_hold_p99_s`, `lock_hold_max_s` | State lock holds of every kind during the advertise dump: bucket upper bounds, median over runs |
| `chg_lock_hold_max_s`, `chg_grpc_wait_p99_s`, `chg_grpc_wait_max_s` | During the change-during-dump dumps: longest hold of any kind; wait of the `grpc_*` kinds |
| `family` | Address family of the originated routes (`--family`): `ipv4` or `ipv6`. Part of a row's identity with `scenario`, `tool` and `routes`. Empty in rows recorded before the column existed; the harness originated only IPv4 then |

The harness prints the `chg_`, `lock_` and `family` columns, in this order,
under "CSV fields" in `results.md`, with `tool` and `routes` first.
