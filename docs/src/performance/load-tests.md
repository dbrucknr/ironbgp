# How we test ironbgp under load

> **You'll need to know:** what a [route](../glossary.md#route), a
> [session](../glossary.md#session), an [UPDATE](../glossary.md#update) and a
> [controller](../glossary.md#controller) are ([Start here](../start/index.md)).

**In short.** Three tests ask three questions about ironbgpd as a daemon that
announces routes for a controller. **Does it stay healthy all day?** (a soak.)
**Where does it break, and does it break safely?** (a ceiling test.) **Does it
keep up with sudden bursts when the router is slow?** (bursts and
backpressure.) This page was published on 2026-12-18, before any of the three
had been run, so that the limits below could not be chosen to fit the results.

**Status: none of these has been run yet.** Results will be added
[below](#results), failures included. What has already been measured is on
[Performance and comparisons](index.md).

## The limits

| What | Limit |
|---|---|
| Blocking one address, with the table at rest | 99 in 100 reach the router within 100 ms of the request |
| Blocking one address, while a full table is being sent | 99 in 100 within 500 ms |
| Memory growth over the soak, between similar periods | at most 5% |
| Routes it must handle safely | 6 million IPv4 |

These are this project's own engineering targets. They don't come from a
standard, and they say nothing about what your network needs. If one changes,
this page will say when and why.

## The soak: does it stay healthy all day?

Some faults need time: memory that is never returned, a file that only grows, a
timer that fires once in a few hours. A soak runs a steady, realistic load for
long enough to show them: 15 minutes, then 1 hour, then 24 hours.

- One ironbgpd, about 2.9 million IPv4 routes, one external BGP router.
- A stand-in controller adds and removes blocks all day, with steady changes,
  bursts and quiet periods in repeating phases, so that like can be compared
  with like.
- Nothing is broken on purpose. Any session reset is a failure, even if the
  routes are right again afterwards. Crashes, restarts and cut links have
  [tests of their own](https://github.com/dbrucknr/ironbgp/tree/main/lab/frr-judge).

## The ceiling: where does it break?

Every system has a limit. What matters is knowing where it is, and that reaching
it does no harm. This test loads 2.9, 4, 6, 8 and 10 million routes, then more,
until something gives. At each step it loads, changes, withdraws, and sends the
whole table again after a session reset. IPv6 gets a climb of its own.

The router may give out before ironbgpd does. So the first climb uses a
lightweight receiver, and router software follows. Each failure is reported
with the part that failed.

**Breaking safely** means refusing new routes clearly and keeping every route
already held. Losing the session, or running out of memory, is a finding.

## Bursts and backpressure: does it keep up?

A router can be slower than the controller. Work then has to wait somewhere, and
the wait has to travel back to whoever is sending it, rather than pile up in
memory. That is backpressure
([the flow model](../how/flow-model.md) shows where it happens in ironbgpd).

- Bursts of 1,000 to 1 million additions, removals, and additions and removals
  of the same routes, with no pause between them.
- The same while the router reads slowly, stops reading for a while, or is
  still receiving a full table.

It passes if the router ends with exactly the last state asked for, memory
returns to near where it was, an urgent block still arrives within its limit,
and nothing is dropped without the controller being told.

## Two routers: does one hold up the other?

One ironbgpd often serves two routers. Urgent changes to the first are timed
while the second is well, then while it is sent the whole table after losing its
session, then while it has stopped reading. At the end both must hold the same
table.

## How a run is judged

- **The router's word, not ironbgpd's.** The controller keeps its own list of
  what it asked for. That list is compared with what the router holds, route by
  route, attributes included.
- **Real traffic, where the lab can forward it.** Probes to blocked addresses
  must stop, and probes to unblocked ones must come back.
- **Every log line is kept.** Warnings and errors are counted by type. A panic,
  or a type nobody has explained, fails the run.
- **Missing data fails.** If the monitoring has a gap, the run has no result,
  and no result is never a pass.
- **The judge is tested too.** We lose a route, let a probe through, reset the
  session, grow memory and log an unknown error on purpose. Each must fail the
  right check before a real run counts.

## What these tests don't show

- **Router hardware.** They use router software on one computer. How a hardware
  router forwards traffic, how many routes it can hold, and how fast it installs
  them have to be measured on that router.
- **Other machines and other loads.** The figures belong to the machine, build
  and workload recorded with them.
- **Months of use.** A day without a fault is not a year without one.

Some router software can't be shared or has licence terms that may restrict
publishing measurements. For Cisco IOS-XR and Juniper Junos we publish the
method and whether a run passed, and no figures.

## Results

Each run adds its date, the exact build, the machine, the commands to repeat it,
the verdicts, and an issue for every failure. A limit is never moved to turn a
failure into a pass. The soak and the ceiling have no published run yet.

### Two routers, 2026-12-27

An urgent change reached the first router in 11 ms or less, whatever the second
was doing, with up to 6 million routes. The limits are a p99 of 100 ms at rest
and 500 ms under load.

| IPv4 routes | Second router | Changes timed | Median ms | p99 ms | Worst ms |
|---|---|---|---|---|---|
| 100,000 | well | 40,045 | 1.2, 1.7 | 1.6, 2.2 | 2.6 |
| 100,000 | sent the table | 2,039 | 4.6, 5.1 | 9.4, 8.9 | 10.8 |
| 100,000 | not reading | 40,045 | 1.2, 1.7 | 4.9, 5.5 | 10.2 |
| 3,000,000 | well | 16,005 | 1.0, 0.9 | 1.6, 1.4 | 2.0 |
| 3,000,000 | sent the table | 6,389 | 2.8, 2.7 | 4.7, 4.8 | 8.9 |
| 3,000,000 | not reading | 16,003 | 1.0, 0.9 | 1.8, 1.5 | 9.7 |
| 6,000,000 | well | 5,002 | 0.9 | 1.5 | 1.8 |
| 6,000,000 | sent the table | 4,513 | 2.9 | 5.4 | 10.7 |
| 6,000,000 | not reading | 5,001 | 0.9 | 1.7 | 8.4 |

Two values are two runs; the worst is of both. There was one run with 6,000,000.

- **What is timed:** from when a change was due to when its UPDATE had been read
  by the first router. Up to 2 ms of that is the test's own timer.
- **The routers are the test's own**, on the same machine, and read as fast as
  they can. This shows what one peer costs another inside ironbgpd. It doesn't
  show how fast a real router acts on a change.
- **A small table that isn't read** may fit in the socket buffers, so the rows
  with 100,000 routes say less about a router that is stuck.
- **Build and machine:** commit `cb17b627`, release build; Core i9-13900K, governor
  `performance`; nothing else running.

```bash
cargo build --release -p ironbgpd -p ironbgp-stress
./target/release/limits peers --sizes 100000 --rounds 40 --span-secs 1 --urgent-interval-ms 2
./target/release/limits peers --sizes 3000000 --rounds 8 --urgent-interval-ms 5
./target/release/limits peers --sizes 6000000 --rounds 5 --urgent-interval-ms 5
```
