# Full-table inbound processing: real internet table

Moved here from the root README. How fast pathvectord takes in a real internet
table from one or several peers.

*Before* is `main` at `1873641`. *After* is the result of
[PR #324](https://github.com/dbrucknr/pathvector/pull/324), which reworked route
storage and the inbound path. Setup:

- Intel i9-13900K (32 threads), Linux, release build, `fib_install = false`.
- CPU at its `performance` setting (cpufreq governor and EPP `performance`). The
  *After* figure was re-checked on 2026-12-02: 1.08–1.14 s there, 2.7–3.1 s
  under a balanced profile (issue #357).
- RIPE RIS rrc00 RIB dump of 2026-07-12 16:00 UTC (`bview.20260712.1600.gz`,
  SHA-256 `fccd1adb0aeff2a0b352ceba234c6dc5330eabb08f8bad3cab902474ec8ec0d8`).
- 1,131,289 IPv4 prefixes per peer. IPv6 is not replayed.
- Peers connect over loopback BGP sessions.

**One peer**: `just mrt`, median of 5 runs, a freshly started daemon for each run.
Both builds were measured with the same timer (candidate revision `e625660`).

| | Before | After | |
|---|---|---|---|
| **Processing time** | 2.37 s | **1.11 s** | 2.1× faster |
| Throughput | ~477k prefixes/s | **~1.02M prefixes/s** | |
| **Daemon RSS** | 1.24 GB | **474 MB** | 2.6× less |

**Several peers sending at once**: `loadtest --scenarios converge`, one run per
loader count. These were measured separately from the single-peer runs, with a
different harness, so don't compare the 1-loader row with the table above.

| Loaders | Converge, before | Converge, after | Peak RSS, before | Peak RSS, after | Longest write-lock hold, before → after |
|---|---|---|---|---|---|
| 1 | 2.16 s | **1.33 s** | — | — | — |
| 2 | 5.59 s | **3.17 s** | 2.6 GB | **0.73 GB** | 5.6 s → ≤ 50 ms |
| 4 | 15.7 s | **7.46 s** | 5.7 GB | **1.22 GB** | > 10 s → ≤ 50 ms |
| 8 | 46.1 s | **16.9 s** | 14.5 GB | **2.21 GB** | > 30 s → ≤ 50 ms |

At 8 loaders, daemon CPU time per prefix fell from 6.2 µs to 2.9 µs.

The lock-hold column applies to this scenario only; it is not a bound. A single large
event still holds the write lock for its whole duration. Tearing down a full-table peer
takes about 2.3 s, for example. That work is tracked as PR-1 in
[PRODUCTION_READINESS.md](https://github.com/dbrucknr/pathvector/blob/main/PRODUCTION_READINESS.md).

## How we measure

Benchmark figures depend on where the clock starts and stops. Here are the choices
behind the figures above, so you can check them or rerun them:

- **Start: the first UPDATE written.** The replayer builds every UPDATE before it
  starts the clock (about 0.16 s for this table, reported separately), so the time
  spent parsing the dump and encoding messages is not counted.
- **Stop: the daemon has applied the End-of-RIB marker.** Each peer sends the IPv4
  End-of-RIB marker after its table
  ([RFC 4724 §2](https://www.rfc-editor.org/rfc/rfc4724#section-2)). One peer's
  UPDATEs are applied in order, so once the daemon reports the marker processed,
  the whole table before it has been applied. The harness checks for that over the
  management API every few milliseconds, so the stop time is accurate to within
  one polling interval.
- **We don't wait for the route count to settle.** Earlier versions waited until
  the route count stopped changing, which streamed the whole table back on each
  poll. That made the measurement mostly measure itself.
- **A run that loses routes fails.** `pathvector-mrt` predicts which prefixes an RFC-conforming
  receiver must keep out of its Loc-RIB: AS_SET (RFC 9774), BLACKHOLE without
  an agreement (RFC 7999), RFC 7606 treat-as-withdraw, and others; see
  [`expect.rs`](https://github.com/dbrucknr/pathvector/blob/main/tools/pathvector-mrt/src/expect.rs). It then compares the daemon's
  Loc-RIB against that prediction prefix by prefix and exits non-zero on any
  difference. A faster run that dropped or wrongly kept routes is not
  recorded.
- **Faster, with the same results.** `just equivalence` replays the same multi-peer
  workload into both builds and compares their Loc-RIB and peer counters across five
  phases: initial load, peer down, peer back, half withdrawn, and routes replaced.
  Apart from one intentional fix (RFC 4271 §9.1.2.2 (e) with unknown IGP costs),
  the two builds were identical.
- **Medians.** A single `just mrt` run varied by up to 0.4 s on the same build,
  so single-peer comparisons use the median of five runs. The multi-peer figures
  are one run each. Treat them as approximate.
- **Kernel route installation is off** (`fib_install = false`). Unprivileged, every
  install attempt fails, so leaving it on would measure error handling. Time spent
  programming the kernel is not included.
- **Memory** is the daemon's resident set size, read from the OS. The
  multi-peer figure is the peak during the scenario.
- **Write-lock holds** come from the daemon's own
  `pathvectord_state_lock_hold_seconds` histogram. "≤ 50 ms" means every hold
  fell in the 50 ms bucket. It is an upper bound, not an exact maximum.

## What these numbers do not show

- **Outbound.** These runs measure taking a table in. Sending one is measured
  separately, with originated routes, under
  [Origination capacity](index.md#measured).
- **Real networks.** Loopback has no network latency, packet loss or slow peers.
- **Kernel FIB programming**, which is disabled for these runs.
- **Other hardware.** The figures come from one machine, and nobody else has
  reproduced them yet. Reports from other hardware are welcome.
- **Other daemons.** See the [head-to-head](index.md#inbound-against-bird-frr-and-gobgp)
  below for BIRD, FRR and GoBGP on the same kind of workload.

## Reproducing

```bash
# The exact dump measured above (latest-bview.gz changes every 8 hours):
curl -O https://data.ris.ripe.net/rrc00/2026.07/bview.20260712.1600.gz

just mrt ./bview.20260712.1600.gz 5                  # one peer, median of 5
just loadtest ./bview.20260712.1600.gz \
    --loaders 8 --scenarios converge --probe-interval-ms 0
just equivalence ./bview.20260712.1600.gz main       # same results as main?
```

To compare against a baseline, check it out and run the same commands. Don't
measure anything else on the machine at the same time.
