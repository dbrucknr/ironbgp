# The origination soak

Hours of work for one ironbgpd with one eBGP router, judged at the end from
records (#286). It looks for what short tests cannot show: memory that creeps
up, a queue that does not empty, a route lost once in a million changes, a
session that drops overnight.

The limits were agreed before any run (#286): single changes reach the router
within 100 ms (p99) at rest and 500 ms during a full load, and memory grows by
at most 5 % between similar periods. The rest are in
`tools/ironbgp-lab/src/soak/plan.rs` and
in every report. This page is how to run it and how each verdict is reached.

```text
 controller (the runner, on the host) --gRPC--> speaker: ironbgpd, AS 64496
                                                  | eth1 198.51.100.2/24
                                                  |   one eBGP session
                                                  | eth1 198.51.100.1/24
 source --eth1-------------------eth2-- router: FRR, AS 64497 --eth3--------eth1-- sink
 192.0.2.130/25             192.0.2.129/25              203.0.113.1/24    203.0.113.10, .11, .20, .21, .32 to .39
```

ironbgpd originates only, with Graceful Restart set up as the
[operator's guide](../../docs/src/operator-guide.md#the-api-driven-origination-profile) has it:
`forwarding_state_after_crash = "replay"`, a `restart_marker`, and an
originated-route limit that fits the controller's list.

The runner is `ironbgp-lab soak` (`tools/ironbgp-lab/src/soak`). It is part
of `ironbgp-lab` because it shares what keeps that tool's route judge
independent of ironbgpd: the route a peer must receive, the adapters that
read the router, the probe judgement and the verdict that fails when nothing
was judged.

## Running it

It needs docker, containerlab and a quiet machine. Nothing else may run on
it: the latency limits are judged, and other load breaks them.

```sh
out=/path/with/room        # outside the repository

# 15 minutes, a million routes: does everything work together?
just lab-soak --out $out

# 1 hour, the full table.
just lab-soak --out $out --routes 2900000 --duration 3600 \
    --steady 180 --burst 60 --quiet 60 --settle 30

# 24 hours, the full table: the release gate (PR-6).
just lab-soak --out $out --routes 2900000 --duration 86400 \
    --steady 1200 --burst 300 --quiet 120 --settle 30 --pool 10000
```

The exit status is 0 only for a pass. The run directory is printed first; its
`report.md` holds the limits and the expected disk use before anything is
deployed, and the results at the end. SIGINT or SIGTERM ends a run early: it
is torn down and reported as incomplete, never as a pass.

`just lab-soak-dashboard RUN_DIR` shows a running soak in Grafana. Start with
**overview** (is it healthy, is anything waiting, does memory grow, are the
BMP stations connected) and **a change's journey** (which stage a change waits
in): each panel says what it shows and what is normal. The soak has no BMP
station, so its panels say "none configured". The daemon and host dashboard
and the [flow diagram](FLOW-DIAGRAM.md) have the detail. It is optional. No
verdict reads it.

`ironbgp-lab soak-judge --dir RUN_DIR` judges the records again.

A finished run ends by writing `record.json`, the summary that is kept when the
captures are not ([the record](../README.md#the-record)). What it needs to say
about the run is found out before anything is deployed, so a day's run cannot
fail for the want of it. If it cannot be written at the end, the run fails; once
the cause is gone, `ironbgp-lab record --dir RUN_DIR` judges the run again and
writes it. A run made before there were records can still be judged with
`soak-judge`, but can have no record: the hash of its topology and the router's
version were not kept.

### With Juniper vJunos-router

`--router vjunos` puts a virtual MX in FRR's place, with
`topology.vjunos.clab.yml` and `router/vjunos.conf`. It needs KVM, an SSH client
and the image, which you build yourself
([vjunos-judge](../vjunos-judge/README.md#getting-and-building-the-image)). It
is Juniper's software: never commit or push it, or use it in CI, and keep
figures from runs against it out of this repository, its issues and its PRs.

```sh
just lab-soak --out $out --router vjunos \
    --router-image vrnetlab/juniper_vjunos-router:<version> \
    --routes 100000 --duration 900 --settle 30 --quiet 60
```

The verdicts and their limits are the same. What differs:

- **The table** is Junos's own JSON over SSH, read and checked for
  completeness by the route judge's reader
  ([how](../vjunos-judge/README.md#how-it-reads-the-router)). A route that
  Junos holds and does not discard by, refuses, does not select or marks stale
  is a difference in `soak.routes`. So is a next hop other than the one sent.
- **Every route goes to the forwarding table**, with a discard next hop. At FRR
  only the probe addresses do.
- **"The router has applied it"** means that Junos's kernel forwarding table
  has the block. The forwarding plane is programmed from that table, and only
  the probes see it.
- **The probe addresses are routed** through the sink's own address, not on
  the link itself.
- **The run starts** once the session has been up for 20 s and a ping crosses
  the router; Junos has 900 s to boot.
- **At most 150,000 routes.** The JSON takes up to 10 kB a route on disk, and
  the runner needs some 50 KB of memory a route while it compares: about
  5 GB at 100,000. More is refused.

## What a run does

After one block that stays for the whole run, cycles repeat until the time is
up. A cycle has four phases:

- **load**: every route is announced again with new attributes, until ironbgpd
  has nothing left to send, and then one probe address is blocked.
  While it is being sent, eight probe addresses of their own are blocked one by
  one, at even points of it;
- **steady**: single blocks and unblocks at a fixed rate, and, once the
  router has applied that block, the same address unblocked and blocked in
  turn;
- **burst**: a scattered part of the table is withdrawn and at once announced
  again, in sizes from 100 to 100,000 routes;
- **quiet**: no change. After the settling time the router's table is read.

A router can have received a whole load and still be working through it: FRR
applied a block sent 5 s after 2.9M routes only seconds later, though it
arrived within a millisecond. So the block that ends the load is reported and
not held to the 2 s limit, and the changes that are begin once it has taken
effect. The run prints how long that took, and fails after 60 s of it.
At least one block is always made at rest: when the router is late or
`--steady` is short, the phase lasts longer than planned.

The eight blocks made during a load show what an attack depends on: how soon a
block stops traffic while the router is still taking in a table. They are
reported apart for the first load, whose routes are all new to the router, and
have no limit, since much of that time is the router's. Each must take effect
before it is ended, which is once the router has caught up, and hold until then.
The time is that of the first probe lost, so it is known to one interval between
probes (50 ms by default).

A load is sent as fast as ironbgpd takes it, or with `--load-rate` at no more
than that many routes a second, which shows whether a router that is given a
table more slowly acts on a block sooner.

The single changes go on through load, steady and burst, by the API's
single-change calls, which go ahead of a batch's backlog (ADR-082), or with `--urgent` by
the urgent calls (ADR-122). They are sent on
time whatever ironbgpd is doing, so that a stall shows in every change it
delays. `--seed` fixes which addresses and in what order. At the end every
route is withdrawn, and ironbgpd is stopped.

## The verdicts

| Verdict | Decided from |
|---|---|
| `soak.routes` | The router's own dump of its table (FRR: MRT, RFC 6396, read with the lab's decoder; vJunos: JSON), against the controller's list: every prefix, with every attribute. At the end of each cycle, at the end, and after the withdrawal |
| `soak.blocking` | Probes to an address blocked throughout, to one toggled, to eight blocked during each load, and to controls beside them, by the live probe judgement's rules (`src/live.rs`) |
| `soak.latency` | The time a request is sent, against the capture of its UPDATE at the router's interface; p50, p99 and worst, over the run and over every interval |
| `soak.sessions` | ironbgpd's counters, the router's record of the session, and the capture: any SYN, FIN, RST, OPEN or NOTIFICATION |
| `soak.memory` | RSS at rest and at its peak, cycle against cycle |
| `soak.resources` | Descriptors, threads, the outbound queue at rest, refused originations, the state directory |
| `soak.logs` | Every line of ironbgpd's log, against `reviewed-log-types.tsv` |
| `soak.process` | Starts, exits, panics, lost tasks |
| `soak.monitor` | The records themselves: gaps, lost packets, clock steps |
| `soak.complete` | Every phase and request of the plan |

A record that is missing, torn or has a gap fails. A run whose limits are not
the agreed ones says so in its report.

**Latency and its error.** Both times come from the host's clock. The start is
taken before the request is written to the ledger and sent, so the figure
includes the controller's own client and is never too small for that reason.
A datagram stamped with its send time crosses the same link once a second:
the delay the capture gives it is the measurement's own error and is printed
beside the results, with the largest step of the clock.

**Memory.** The first quarter of the cycles is warm-up: shown, not judged.
The median of the first third of the rest is compared with the median of the
last third, so neither warm-up nor one odd cycle decides. A leak too slow for
the 5 % limit is looked for as a trend: if the cycles rise steadily
(Mann-Kendall, 1 % significance), the rise (Theil-Sen) is projected over 30
days and must stay within twice the starting RSS. A trend needs six hours and
ten judged cycles; a shorter run says it was not judged.

**Logs.** A new WARN or ERROR type fails the run. If it is harmless, add it to
`reviewed-log-types.tsv` with the reason, in a reviewed change. Lost lines
cannot be listed.

## If something fails

The first time each kind of problem is seen, what both ends say is saved in
`evidence/NN/`. The run goes on, unless its results would mean nothing:
ironbgpd or a container is gone, no sample can be read, the disk limit is
reached. Router tables that differed are kept (three at most).

## Disk

One capture holds the whole session: a single change takes about 250 octets
of it, and a load of the full table 10 octets a route. `report.md` gives the
estimate for a run before it starts. The run is refused if twice that is not
free, and stopped if it uses more. With the commands above it is 0.8 GB for
15 minutes, 2.4 GB for an hour and 12 GB for 24 hours, 7.3 GB of that the
capture.

## Proving it can fail

`just lab-soak-controls` runs a small soak that must pass, then one for each
fault, each of which must fail the verdict that watches for it and no other
but those the fault really breaks. `--fault a,b` picks some.

Those runs are small, so their limits are loose: 1 and 3 seconds for latency,
because the machine may be busy, and 25 % for the growth of RSS. With 20,000
routes ironbgpd takes some 25 MiB, and that moves by a tenth from one cycle to
the next: too much to judge 5 % by. Whether 5 % can be judged at
the size of a real run is for the 15-minute stage to show.

| Fault | What it does | Must fail |
|---|---|---|
| `drop-route` | a route on the list is never sent | `soak.routes` |
| `wrong-attribute` | a route is sent with one community more | `soak.routes` |
| `remove-at-router` | the router refuses a route it holds | `soak.routes` |
| `leak-probe` | the router forwards to the blocked address for a second | `soak.blocking` |
| `delay` | one change in ten is late | `soak.latency` |
| `session-reset` | the router resets the session | `soak.sessions` |
| `memory-growth` | routes nobody listed are added in every cycle | `soak.memory` |
| `unknown-warn` | a request larger than ironbgpd takes, refused with a warning | `soak.logs` |
| `log-loss` | the log is not read for a while | `soak.logs` |
| `stop-capture` | tcpdump ends early | `soak.monitor` |
| `stop-sampler` | the sampler pauses | `soak.monitor` |
| `kill-daemon` | ironbgpd is killed | `soak.process` |
| `stop-early` | the run is stopped | `soak.complete` |

`soak.resources` has no live fault. It, a panic, a second start, a clock step
and a torn record are shown to fail on recorded data only
(`src/soak/judge_tests.rs`).

## What it cannot show

- Any other router. FRR keeps the routes in BGP and installs only the probe
  addresses, and vJunos-router's forwarding plane is virtual, so nothing is
  said about a hardware table. `--router` refuses the others until
  `src/soak/router.rs` can read their tables.
- With vJunos, whether the forwarding table holds the whole list: only the
  probe addresses are checked there. Its routing table is compared whole.
- Where a delay arises beyond the router's interface: the latency ends there.
  The probes cover the rest for one address.
- A fault that repairs itself between two looks: a route lost and sent again
  between checkpoints shows only if it was a single change.
- Recovery: nothing is broken on purpose in a real run.
