# Performance results

This page only points at recorded results; it states no figures of its own,
so it cannot fall out of date with them. Every recorded result names the
commit, host, settings and command it came from. Compare two results only
after reading what changed between their commits and their harnesses.

How to run each harness is on [Benchmarks and harnesses](commands/benchmarks.md).

## Origination capacity (`capacity`)

The workload of a route-origination speaker: routes pushed through the API and
advertised to receiving routers, judged from the receivers' tables.

| Result | Contents |
|---|---|
| [capacity.csv](https://github.com/dbrucknr/pathvector/blob/main/pathvector-stress/results/capacity.csv) | One row per run, scenario, daemon and route count, for comparison across runs. Columns are explained in the results README |
| [results/README.md](https://github.com/dbrucknr/pathvector/blob/main/pathvector-stress/results/README.md) | The list of runs, what every run must record, how to add one, and caveats when comparing runs |
| [2026-12-02-capacity-3m.md](https://github.com/dbrucknr/pathvector/blob/main/pathvector-stress/results/2026-12-02-capacity-3m.md) | The first run: 100k to 4M routes, pathvectord against GoBGP, one and two BIRD receivers |
| [2026-12-03-adj-rib-out-aspath.md](https://github.com/dbrucknr/pathvector/blob/main/pathvector-stress/results/2026-12-03-adj-rib-out-aspath.md) | Memory before and after sharing the exported `AS_PATH` and pre-sizing the Adj-RIB-Out |
| [2026-12-03-intern-originated-attrs.md](https://github.com/dbrucknr/pathvector/blob/main/pathvector-stress/results/2026-12-03-intern-originated-attrs.md) | Memory before and after interning originated attributes (ADR-025) |
| [2026-12-03-outbound-walk.md](https://github.com/dbrucknr/pathvector/blob/main/pathvector-stress/results/2026-12-03-outbound-walk.md) | The paced table walk (#281), with changes during a dump and state-lock holds |

New runs are added as a dated file in `pathvector-stress/results/` plus rows
appended to `capacity.csv`; never edit earlier rows.

## Inbound full table and head-to-head

| Result | Contents |
|---|---|
| [README.md, Performance](https://github.com/dbrucknr/pathvector/blob/main/README.md#performance) | Full-table inbound processing on a real internet table, before and after the route-storage rework, with the exact dump and commands to reproduce |
| [pathvector-loadtest/HEADTOHEAD.md](https://github.com/dbrucknr/pathvector/blob/main/pathvector-loadtest/HEADTOHEAD.md) | pathvectord, BIRD, FRR and GoBGP on the same full-table workload: findings, results, method, caveats |
| [pathvector-mrt/README.md](https://github.com/dbrucknr/pathvector/blob/main/pathvector-mrt/README.md) | How the single-peer replay measures and how to read its output |

## Historical

These predate the harnesses above; read them as history, not as current
figures.

| Result | Contents |
|---|---|
| [pathvector-stress/README.md, Baseline results](https://github.com/dbrucknr/pathvector/blob/main/pathvector-stress/README.md#baseline-results-2026-06-17-apple-m2-max-release-binary) | The synthetic `stress` harness against GoBGP |
| [plans/performance-history.md](https://github.com/dbrucknr/pathvector/blob/main/plans/performance-history.md) | Memory over successive optimisations, from the same harness |
| [plans/criterion-benchmarks.md](https://github.com/dbrucknr/pathvector/blob/main/plans/criterion-benchmarks.md) | The plan for the criterion micro-benchmarks, with expected orders of magnitude; no recorded criterion results are kept in the repository |

## Readiness

Whether the measured envelope is enough for a deployment is decided in
[PRODUCTION_READINESS.md](https://github.com/dbrucknr/pathvector/blob/main/PRODUCTION_READINESS.md),
not here, and the targets a deployment needs are in
[ROUTE_ORIGINATION_PROFILE.md](https://github.com/dbrucknr/pathvector/blob/main/ROUTE_ORIGINATION_PROFILE.md#latency-targets).
