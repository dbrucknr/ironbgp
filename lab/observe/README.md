# Observe lab: daemon, host and router on one timeline

The [`ceos-block`](../README.md) lab (pathvectord, an Arista cEOS router, a
probe source and sink) with an observability stack beside it, so that while a
scenario runs you can watch pathvectord, the host and the router on one live
timeline in Grafana, and keep the data afterwards. Nothing in pathvectord
changes: it is observed through its Prometheus endpoint, `/proc`, `ss`, the
probe stream and the router's gNMI telemetry.

```text
                         pull, 1 s                          push (gNMI)
 speaker  pathvectord /metrics :9179  ────┐       ┌──── gnmic ◄──── router (cEOS) gNMI :6030
          procmon   (speaker netns) :9101 ┤       │ remote write       ON_CHANGE: BGP state, prefix counts
 router   routermon (router netns) :50001 ┼──► prometheus ◄─┘        SAMPLE 1 s: EOS agents' CPU, memory
 sink     probe_exporter.py :9102  ───────┘   127.0.0.1:9090
                                                   │
                                                grafana  127.0.0.1:3000 (anonymous, read-only)

 burst.py (on the host) ── pathvector client ──► speaker gRPC :51200   (block / unblock)
                        └─ POST /mark ─────────► probe exporter        (when each RPC was asked for)
```

Lab values only: RFC 5398 AS numbers, RFC 5737 / RFC 3849 addresses,
198.18.0.0/15 (RFC 2544) for bulk routes, and the lab block community
`64496:666`. The router is configured as in `ceos-block` (recognition by
community, discard next hop) plus a gNMI server.

## Collection model

| Source | How | Rate | Why |
|---|---|---|---|
| pathvectord's own metrics (`pathvectord_*`) | Prometheus scrape | 1 s | aggregates (gauges, counters, histograms) need no timestamps of their own; no daemon change |
| pathvectord process, threads, BGP socket; host CPU/load/memory | `hosts/procmon.py` sidecar in the speaker's netns, scraped | 1 s | see [Why a sidecar](#why-a-sidecar-and-not-node-exporter) |
| EOS agents (Bgp-main, IpRib, FibServices, KernelFib, Sysdb) at 1 s; router's BGP socket | the same script in the router's netns (`routermon`), scraped | 1 s | EOS refreshes its own process telemetry only every 30 s |
| block and unblock latency | `hosts/probe_exporter.py` wraps `probe.py sink`, scraped | 1 s | the probe stream, on the same clock and timeline |
| router BGP state and prefix counts | gNMI ON_CHANGE, gnmic → Prometheus remote write | as it changes | push, with the router's own timestamp |
| router agents' CPU and memory | gNMI SAMPLE 1 s, gnmic → remote write | 1 s (values refresh every 30 s) | these leaves do not support on-change usefully |

gnmic writes into Prometheus with **remote write** (Prometheus runs with
`--web.enable-remote-write-receiver`) rather than exposing a page for
Prometheus to scrape. A scraped page only shows the latest value at each
scrape, stamped with the scrape time: a session that goes down and up within
one interval would not appear at all, and every change would be late by up to
a scrape. Remote write keeps each update as its own sample with the time the
router stamped on it. The cost is that a value that has not changed has no
recent sample, so the dashboard reads gNMI series with
`last_over_time(...[12h])`, and Prometheus accepts samples up to a day old
(`out_of_order_time_window`), for the initial sync of a state that changed
long ago.

### gNMI paths: on-change or sampled, and how it was checked

All under `/network-instances/network-instance[name=default]/protocols/protocol[identifier=BGP][name=BGP]/bgp/neighbors/neighbor`
unless shown otherwise.

| Path | Mode | Seen in the smoke test |
|---|---|---|
| `state/session-state` | ON_CHANGE | updates only at transitions: `neighbor shutdown` at t, IDLE stamped t+0.18 s; `no neighbor shutdown`, ACTIVE then ESTABLISHED 2 s later; nothing while the session was steady |
| `state/established-transitions` | ON_CHANGE | 1 → 2 with the re-establishment, no other updates |
| `afi-safis/afi-safi[afi-safi-name=IPV4_UNICAST\|IPV6_UNICAST]/state/prefixes` (`received`, `received-pre-policy`, `installed`, `sent`) | ON_CHANGE | 0 → 3000 on load, 3000 → 0 at the shutdown, 0 → 3000 after it, 3000 → 0 on unload; no updates in between. **EOS refreshes these counters about every 2 s**: a single route that stayed 6 s showed as 0 → 1 → 0, each about 2 s after its RPC, but 50 block/unblock cycles of 0.5 s each produced no update at all |
| `/system/processes/process/state/{name,cpu-usage-user,cpu-usage-system,cpu-utilization,memory-usage}` | SAMPLE 1 s | gnmic receives one sample a second, but EOS changes the values (and their timestamps) only every 30 s; gnmic re-stamps them with the receive time (`event-override-ts`) so Prometheus keeps them |

How to check it yourself: `docker logs -f clab-pv-observe-gnmic` prints every
on-change update as it arrives (the process samples are not printed). With
the lab idle it prints nothing; shut the neighbor on the router and the
session-state and prefix updates appear:

```sh
docker exec clab-pv-observe-router Cli -p 15 -c $'configure\nrouter bgp 64497\nneighbor 198.51.100.2 shutdown\nend'
docker exec clab-pv-observe-router Cli -p 15 -c $'configure\nrouter bgp 64497\nno neighbor 198.51.100.2 shutdown\nend'
```

Things learnt about cEOS 4.32.0F's telemetry on the way:

- `/system/cpus` and `/system/memory` describe the **host**, because cEOS-lab
  shares the host's kernel. They are not subscribed.
- `cpu-usage-user` / `cpu-usage-system` are in clock ticks (1/100 s), not the
  nanoseconds OpenConfig specifies (checked against `/proc` of the same
  agents); the dashboard divides by 100.
- A process's `args` leaf carries the container's environment, which names
  host paths; only the leaves above are subscribed.
- EOS's default control-plane ACL drops TCP in the router's namespace except
  listed ports; `routermon` listens on 50001, inside the permitted
  50000-50100 range, so the router's configuration needs no ACL change.

### Why a sidecar, and not node-exporter

The process/host exporter is `hosts/procmon.py`, run in the lab's existing
`netshoot` image, in the network namespace of the node it watches, with the
host's `/proc` bound read-only. node-exporter reports host totals but nothing
per process or per thread, and process-exporter reports processes and threads
but nothing about a socket's queues; both would still need the host's `/proc`
to see a process in another container. One small script gives per-thread CPU,
RSS and the BGP socket's queues (`ss -tmi`: Send-Q, notsent, Recv-Q, skmem,
RTT, cwnd, retransmissions) for any named process, and it picks the process
in its own network namespace, so two labs on one host do not mix. It reads
everything at scrape time and keeps nothing.

### The probe latencies

`probe_exporter.py` runs `probe.py sink` (unchanged, from `../common/hosts`)
as a child and reads its records. The source sends a target and a control
probe each tick with the same sequence number, so a control that arrived
without its target means the target was lost. `burst.py` marks the time of
each block and unblock RPC (`POST /mark`), and the exporter measures as
`tools/pathvector-lab` does:

- **block**: send time of the first lost target probe at or after the block
  RPC, minus the RPC time (an upper bound on when the block took effect);
- **unblock**: receive time of the first target probe sent at or after the
  withdraw RPC, minus the RPC time.

Resolution is one probe tick: 2 ms at the default 500 probes/s
(`PV_OBS_PROBE_RATE`). Both include the `pathvector` client's own start
(a process per RPC; `burst.py` prints it as `rpc_p50`). It also counts control
probes lost (must stay 0). A control counts as lost once it has been missing for
`--timeout` (10 s), so one that arrives out of order is not counted. It judges each block window as `block_window` in
`tools/pathvector-lab/src/probe.rs` does: the window is the target probes sent
between the block and the unblock RPC, by send sequence, and every one of them
delivered after the first lost one counts, *however late it arrives*. A closed
window therefore takes late receipts for 30 s (`--settle`; at most 1000
windows are kept) before its count is fixed. `pv_lab_probe_delivered_after_block`
is that count over every window (a gauge: a late arrival of the first lost
probe moves the first loss, and the count can drop, as it would in
`probe.rs`); `pv_lab_probe_block_revised_total` counts windows whose final
first loss is not the one the live latency was taken from; and
`pv_lab_probe_late_unclassified_total` counts late receipts for windows no
longer kept, so nothing is dropped silently. The Rust probe itself is not
used here; it judges a whole run afterwards, not live.

The exporter's window judgement has replay tests, with no network or lab:

```sh
python3 -m unittest discover -s lab/observe/hosts -p 'test_*.py'
```

CI runs them, with that command, in the Book job of `.github/workflows/ci.yml`.

It also has a differential test against `block_window` itself:
`hosts/differential.py` feeds 3000 seeded random probe streams (ticks
straddling an RPC, receipts long after the unblock, reordering, losses of
targets and controls, leaks through a block, late marks) to the exporter, and
`tools/pathvector-lab/tests/exporter_differential.rs` judges the same probes
with `block_window` and fails on any difference in the probes sent,
delivered, and delivered after the first loss, per window. It runs in
`cargo test` (CI's Test job), and needs `python3`:

```sh
cargo test -p pathvector-lab --test exporter_differential -- --nocapture
```

The comparison is made at settle time, once every receipt is in and before
any window is evicted; while a window is still open to late receipts, its
count is provisional by design. Every replay must match.

A target probe that never arrives has no send time at the sink, and
`block_window` places probes by their send time. So the source runs
`probe.py send --history 4`. Each datagram then carries the send times of
every destination's datagrams for the last 4 ticks (about 540 bytes with four
destinations), and the sink copies them into its record. That is an opt-in
field: `probe.py` sends without it by default, and `probe.rs` ignores it. The
exporter places a lost target by the send time a later datagram carried. Only
if every datagram of the pair is lost for 4 ticks after the target does it
fall back to the control's send time (microseconds later), or to the known
probes on either side.

Without the history, those fallbacks miscount some ticks. One case is an RPC
that falls between a lost target and its control. The other is a tick with
target and control both lost at a window's edge. Over the default 3000
replays (`PV_LAB_DIFF_HISTORY=0`), 801 replays miscount:

- 60 report a different number of deliveries after the block.
- 51 of those report more than `block_window`: a false alarm.
- 9 report fewer: a leak hidden.

An example of hiding a leak: the first probe of the window is lost whole and
the rest leak through. The sink then sees no loss at all
(`test_a_tick_lost_whole_at_the_window_edge_is_placed_by_the_history`).

Carrying only the paired target's send time in each control
(`--history 1`) still leaves 245 replays miscounted, 9 of them low, because
it does not cover a tick lost whole. `--history 2` leaves 7, none low.
`--history 4` leaves 0, with 0 replays unplaceable, in 3000 replays of seed 1
and 10000 each of seeds 2 to 5.

The generator makes straddles and losses far more often than a live run
would.

## Running it

Requirements: those of the [containerlab tutorial](../../docs/src/tutorials/containerlab/index.md),
a cEOS-lab image you imported yourself (`docker import cEOS-lab-4.32.0F.tar.xz
ceos:4.32.0F`), the `pathvector` client on `PATH` (or `PV_OBS_CLI`), and
Python 3 on the host. All other images are pinned by digest and pulled on the
first deploy: Prometheus 3.8.0, Grafana 12.3.0, gnmic 0.42.1, netshoot, and
grpcurl 1.9.3 for `burst.py load`.

```sh
docker build --target pathvectord -f tools/pathvector-e2e/Dockerfile.pathvectord -t pathvector-lab:observe .
cd lab/observe
export PV_LAB_SPEAKER_IMAGE=pathvector-lab:observe CLAB_LABDIR_BASE=/tmp
containerlab deploy -t topology.clab.yml
```

Open <http://127.0.0.1:3000> (the dashboard is the home page; anonymous
viewers are read-only, the admin login is the image's lab default). Prometheus
is on <http://127.0.0.1:9090>. Both are published on loopback only; the
containerlab management network is reachable from the host only.

Drive it:

```sh
./burst.py load --count 3000          # 3000 /32s from 198.18.0.0/15, one RPC
./burst.py cycles --n 50 --pretty     # 50 block/unblock cycles of 203.0.113.10
./burst.py cycles --n 20 --dst 2001:db8:200::10
./burst.py unload --count 3000
```

### Keeping the data

Before destroying the lab:

```sh
./export.sh /path/to/run-dir          # TSDB snapshot, gnmic event log, speaker log
containerlab destroy -t topology.clab.yml --cleanup
```

`export.sh` takes a Prometheus TSDB snapshot (admin API) and copies it out
with `docker cp`; its header shows how to serve it again with any Prometheus,
or dump every sample as OpenMetrics text with `promtool tsdb dump-openmetrics`.
The snapshot keeps the gNMI samples with the router's timestamps.

## The dashboard

`grafana/dashboards/pathvector-lab.json`, provisioned read-only with the
Prometheus datasource (`grafana/provisioning/`). Every panel has a
description in Grafana; in short:

| Panel | Shows | Source |
|---|---|---|
| Block and unblock latency, p50/p99 over 30 s | the latency histograms; dots are each cycle's latest value | probe exporter |
| Cycles and failures in the time range | blocks marked, marks never resolved, control probes lost, target probes delivered after a block (probe.rs `block_window`, late receipts included), windows revised, late receipts unclassified (all but the first must be 0) | probe exporter |
| Outbound pending prefixes and oldest pending | `pathvectord_bgp_outbound_pending_prefixes`, `..._oldest_pending_seconds` | pathvectord |
| UPDATEs per second | rate of `pathvectord_bgp_updates_{sent,received}_total` | pathvectord |
| State lock wait / hold, p99 by call site | `pathvectord_state_lock_{wait,hold}_seconds` | pathvectord |
| pathvectord CPU and RSS | user/system CPU (cores), resident set | procmon |
| pathvectord CPU by thread name | per-thread CPU, summed by name | procmon |
| Routes: originated, advertised | `pathvectord_bgp_originated_routes`, `..._adj_rib_out_prefixes` | pathvectord |
| BGP socket queues (both ends) | Send-Q, notsent, Recv-Q of the session's socket at the speaker and at the router | procmon, routermon |
| Session up | pathvectord's `session_up` and the router's session-state == Established | pathvectord, gNMI |
| Router: prefixes from the speaker | received, pre-policy, installed per family | gNMI on-change |
| Router: BGP FSM state | session-state as FSM number, established-transitions | gNMI on-change |
| Router agents: CPU / memory (gNMI) | EOS agents' CPU (cores) and memory, 30 s refresh | gNMI sample |
| Router agents: CPU at 1 s | the same agents from `/proc` | routermon |
| Host: CPU busy and load | the host all containers share; a busy host distorts every latency | procmon |
| Collection health | `up`, scrape duration, remote-write samples in | Prometheus |

## Does observing distort the measurement?

First evidence, 2026-12-06, cEOS 4.32.0F, x86-64 host with 32 CPUs shared
with other work (1-minute load given per run). Each run: `load --count 3000`,
`cycles --n 40 --hold 0.3 --gap 0.3`, `unload`, about 27.5 s. "scrape" is the
lab as it is; "none" is the same with the Prometheus container stopped, so
nothing scrapes pathvectord or the sidecars. pathvectord's CPU is the change
in utime + stime of its process over the run (10 ms ticks); latencies are
from the probe exporter's per-cycle results. Runs alternated.

| Run | Mode | Load 1m | pathvectord CPU | CPU % of a core | block p50 | block p99 | unblock p99 |
|---|---|---|---|---|---|---|---|
| 0 | scrape | 1.09 | 0.30 s | 1.09 | 8.70 ms | 10.04 ms | 11.02 ms |
| 1 | none | 6.50 | 0.29 s | 1.03 | 9.18 ms | 21.51 ms | 19.51 ms |
| 2 | scrape | 7.04 | 0.31 s | 1.12 | 8.66 ms | 10.49 ms | 10.06 ms |
| 3 | none | 4.13 | 0.27 s | 0.98 | 8.79 ms | 10.93 ms | 10.43 ms |
| 4 | scrape | 2.60 | 0.32 s | 1.16 | 8.99 ms | 10.13 ms | 10.53 ms |
| 5 | none | 1.42 | 0.26 s | 0.95 | 8.58 ms | 10.79 ms | 10.46 ms |

Scraping at 1 s costs pathvectord about 0.04 s of CPU per 27.5 s run (1.12 %
against 0.99 % of a core on average): about 1.5 ms of CPU per scrape, near the
10 ms tick resolution of three runs, so a bound rather than a precise figure.
Block latency shows no effect: p50 8.7-9.0 ms either way, p99 10.0-10.5 ms
scraped against 10.8-10.9 ms unscraped, apart from run 1 (21.5 ms), which ran
while the host's load was 6.5. Host load moves p99 more than scraping does;
the host panel is there to show it. 40 cycles a run is a small sample for a
p99: it is the largest of the 40.

## Known gaps

- pathvectord's gRPC event streams (`WatchPeers`, `WatchRoutes`) are not on
  the timeline yet; they would add per-event daemon timestamps.
- The router-side prefix counters refresh about every 2 s on cEOS, so they
  show sustained changes, not sub-second blocks; the probe and the
  `fibmon`-style kernel route log of `ceos-block` are the fine-grained
  router-side signals.
- Only cEOS: there is no FRR variant (FRR has no gNMI server; its telemetry
  would be a different collector).
- `pathvectord_bgp_adj_rib_out_prefixes` stayed 0 while 3000 originated
  routes were advertised to the router (the router counted 3000 received):
  the gauge appears to be refreshed only on paths that originating over gRPC
  does not take. Recorded here; the daemon is unchanged by this lab.
- The lab name is fixed (`pv-observe`), because the Prometheus and gnmic
  configurations address the nodes by container name.
