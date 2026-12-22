# Performance and comparisons

> **You'll need to know:** what [origination](../glossary.md#origination), a
> [route](../glossary.md#route), [End-of-RIB](../glossary.md#end-of-rib) and a
> receiving peer are ([Start here](../start/index.md)). Commands to rerun every
> figure: [Benchmarks and harnesses](../commands/benchmarks.md).

**In short.** On one machine, over loopback, to one or two receiving routers,
ironbgpd has been measured originating 1M to 3M IPv4 or IPv6 routes and sending
them as a full table, while a controller blocked and unblocked single prefixes. It
has been compared with BIRD, FRR and GoBGP taking full tables in from 1 to 8
peers, and with GoBGP originating and sending 3M routes. Several
things a production deployment depends on have **not** been measured yet; they
are listed below, and nothing on this page should be read as covering them.

Every figure here is rendered from a file in the repository when the book is
built, and each comes with its commit, machine, method and date. The tables
below are copied by the build, not by hand.

## Measured

### Compared with other open-source daemons (2026-12-22)

From [the 2026-12-22 report](../gen/results/2026-12-22-remeasure.md#compared-with-other-open-source-daemons):
ironbgpd at `5c71cc0` against BIRD, FRR and GoBGP taking full tables in, and
against GoBGP originating and sending.

{{#include ../gen/extract/comparison-2026-12-22.md}}

#### Queued comparisons

Not measured yet: OpenBGPD, RustyBGP and Holo in both comparisons, ExaBGP for
origination only, and sending compared with BIRD, FRR and OpenBGPD. Each
needs harness support first. They are tracked in
[#669](https://github.com/dbrucknr/ironbgp/issues/669).

### Re-measured on current `main` (2026-12-22)

From [the 2026-12-22 report](../gen/results/2026-12-22-remeasure.md):
`main` at `5c71cc0`, the same harnesses, receivers, settings and placement as
2026-12-11 (the machine's 16 P-core threads), on a quiet host. Each "before"
is the 2026-12-11 figure for the same scenario. 2026-12-11's host was busy, so
part of each gain belongs to the host. That report also lists what got worse
and what could not be compared.

{{#include ../gen/extract/capacity-2026-12-22-headline.md}}

The previous re-measure, on a busier host:
[the 2026-12-11 report](../gen/results/2026-12-11-remeasure.md).

### Origination and sending a full table (2026-12-04)

From [the 2026-12-04 report](../gen/results/2026-12-04-capacity-ipv4-ipv6.md):
`main` at `3197a95`, Intel i9-13900K (32 threads) with the CPU at its
`performance` setting, Linux, release build, one BIRD 3.4.1 receiver over
loopback, 4,096-octet messages, synthetic routes sharing one set of attributes,
3 interleaved runs per point. "Block p99" runs from the API call to the UPDATE
seen on the wire in a packet capture, not from the daemon's own counters.

{{#include ../gen/extract/capacity-2026-12-04-headline.md}}

**These are bulk rates, not sustained change rates.** In that report the API
took in 3M routes in a median of 4.68 s (IPv4) and 4.60 s (IPv6) (`originate s`),
and the receiver had the whole table, with End-of-RIB, a median of 7.54 s
(IPv4) and 7.84 s (IPv6) after the first call (originate → End-of-RIB).
That is the time to load and send one table in bulk. It is **not** a rate at
which individual changes can be made and sent continuously: the single-prefix
block/unblock changes in the same runs were made every 20 ms, at most 16 in
flight. A sustained change rate has not been measured (see below).

### Every recorded capacity run

The full `capacity.csv`, grouped by date, commit and machine, is rendered on
[Capacity data](../gen/capacity.md). The 2026-12-02 rows, and the `A2` rows
of 2026-12-11 and 2026-12-22, include GoBGP 4.12 as a second origination
daemon, with the caveats in
[the 2026-12-02 report](../gen/results/2026-12-02-capacity-3m.md); the other
rows compare ironbgpd builds with each other.

### Inbound against BIRD, FRR and GoBGP

The inbound table [above](#compared-with-other-open-source-daemons-2026-12-22)
is the 2026-12-22 result of [HEADTOHEAD.md](../gen/results/headtohead.md#results):
the same full-table workload taken **in** from 1, 4 and 8 peers. It does not
measure sending. That page keeps the earlier results (2026-12-02 and
2026-12-11), the same-session comparison of ironbgpd builds and each daemon's
best-route count.

Caveats, as recorded with the results:

{{#include ../gen/extract/headtohead-caveats.md}}

More: [Full-table inbound processing](inbound.md) (ironbgpd before and after
its route-storage rework) and the older [synthetic stress test](stress.md).

## Not yet measured

None of the following has a recorded result. Do not infer them from the bulk
figures above.

| Not measured | Why it matters | Where it is tracked |
|---|---|---|
| **Sustained change rate.** Millions of individual changes per second, or any sustained rate above the cadence above | A controller that changes many prefixes continuously needs a per-change rate, not a bulk load time | A planned limits sweep; see [PRODUCTION_READINESS.md](https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md) |
| **More than two receiving peers at scale** | Two receivers were measured at 1M, 2.9M and 3M on 2026-12-11 and 2026-12-22; more were not, and receivers that drain at different speeds were not | [capacity.csv](../gen/capacity.md) (`Receivers` column) |
| **Real router hardware** | The receiver was BIRD on the same host; the target router software may accept routes at a different pace. [`lab/xrd`](https://github.com/dbrucknr/ironbgp/blob/main/lab/xrd/README.md#results) measures Cisco XRd vRouter's control plane for anyone with an XRd licence (figures not published); on the release tested, routes sent during a full-table load reached its FIB only after the whole table | [#287](https://github.com/dbrucknr/ironbgp/issues/287) |
| **Network delay and loss** | Loopback has none | The 2026-12-04 report's caveats |
| **Soak** (hours to days) | The capacity runs lasted 1 to 7 minutes each | [#236](https://github.com/dbrucknr/ironbgp/issues/236), [#286](https://github.com/dbrucknr/ironbgp/issues/286); harness: `just soak` |
| **Sending compared with BIRD, FRR and OpenBGPD** | Sending has been compared with GoBGP only; HEADTOHEAD.md measures inbound only | [#669](https://github.com/dbrucknr/ironbgp/issues/669) |
| **OpenBGPD, ExaBGP, RustyBGP and Holo** | No harness drives them yet; ExaBGP would be measured for origination only | [#669](https://github.com/dbrucknr/ironbgp/issues/669) |

Whether the measured envelope is enough for a deployment is decided in
[PRODUCTION_READINESS.md](https://github.com/dbrucknr/ironbgp/blob/main/PRODUCTION_READINESS.md);
the latency targets come from
[Pilot, Parameters](../deploy/pilot.md#parameters).

## Method

How to reproduce each kind of figure:

| Figure | Harness and command | Method |
|---|---|---|
| Origination, memory, send times, block latency | `just headtohead-images`, then `just capacity …` with the command in the report's Method section | [2026-12-04 report, Method](../gen/results/2026-12-04-capacity-ipv4-ipv6.md#method); wire latencies also need a packet capture, described there |
| Inbound head-to-head | `just headtohead ./latest-bview.gz --peers 1,4,8 --runs 3` | [HEADTOHEAD.md, Method](../gen/results/headtohead.md#method) |
| Inbound, one peer and several | `just mrt <dump> 5`, `just loadtest <dump> --loaders 8 --scenarios converge --probe-interval-ms 0` | [Full-table inbound processing](inbound.md#how-we-measure) |
| Behaviour unchanged by a performance change | `just equivalence <dump> main` | [tools/ironbgp-loadtest/README.md](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-loadtest/README.md#equivalence-does-a-change-alter-behaviour) |

To add a result: follow [Adding a run](../gen/results/index.md#adding-a-run).
The dated report and the new `capacity.csv` rows appear in this book on the next
build.

## All reports

- [Results index](../gen/results/index.md) and every dated report under it
- [Capacity data](../gen/capacity.md)
- [Head-to-head (inbound)](../gen/results/headtohead.md)
- Historical: [ironbgp-stress baseline](https://github.com/dbrucknr/ironbgp/blob/main/tools/ironbgp-stress/README.md#baseline-results-2026-06-17-apple-m2-max-release-binary)
