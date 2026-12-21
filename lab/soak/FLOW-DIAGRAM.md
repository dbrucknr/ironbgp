# The flow diagram: where the work is waiting, live

`grafana/dashboards/ironbgp-flow.json` ("ironbgp lab: flow",
<http://127.0.0.1:3000/d/ironbgp-soak-flow>) draws the chain of
[the flow model](../../docs/src/how/flow-model.md) as boxes joined by arrows,
from the soak's metrics, refreshed every second (`just lab-soak-dashboard`).
In the soak only the speaker is scraped: the router's side (its socket,
`Bgp-main` CPU, gNMI counts) and the probe figures came from the cEOS observe
lab, since retired, and stay empty. Each box is a stage, coloured
by how much of the last 5 s it spent at its bound; each arrow shows how fast
work moved through it. A stage with no metric is drawn grey and says so: no
box borrows another stage's metric.

![The flow diagram during a full resend of 1,000,000 routes](flow-diagram.png)

*During a full resend of 1,000,000 routes, after the router reset the
session, from a debug build (see [How it was checked](#how-it-was-checked)). The image predates
two later changes: the router arrow's label now reads "net Δ installed" and
its colour follows the size of the change, and the lock box lists the pump's
share of the hold and says that its colour is waiting, not held.*

```text
INBOUND   peer router ─▶ TCP receive buffer ─▶ session task (read) ─▶ forwarder ─▶ shared channel ─▶ event loop + state lock ─▶ watch streams
                                                   ▲                                                    ▲         │
                                          session commands                                    management API      │
                                                                                                                 ▼
OUTBOUND  router RIB→FIB ◀─ peer router (reads) ◀─ writer + kernel send buffer ◀─ UPDATE channel ◀─ pump ◀─ outbound queue
          probe: a block reaching the wire, end to end
```

Below the canvas, two time series show the same values over time: the
saturation of each coloured stage, and the arrows' rates with the outbound
backlog. The "daemon and host" dashboard has the rest of the soak's panels.

## Reading it

Start from the symptom and follow the arrows downstream. The blockage is the
**last red box**: boxes upstream of it fill and turn red or amber, boxes after
it idle. When the narrowest stage is the peer router, the chain is working as
designed: the daemon cannot make a peer read faster
([ENGINEERING_PRINCIPLES.md](../../ENGINEERING_PRINCIPLES.md#let-work-flow-through-bounded-stages)).

## What the colours mean

Every coloured value is over the last 5 s: five scrapes at Prometheus's 1 s
interval. No threshold is tuned to the lab: each is either "more than zero"
or the half-way point of a fraction whose bound is 1. The one floor is the
state lock's: a wait shorter than its histograms' first bucket (50 µs) is not
counted as waiting, because the histogram cannot tell it from taking a free
lock.

- **Saturation boxes.** The value is the fraction of the last 5 s the stage
  was at its bound, so that work in front of it had to wait (for what "at
  its bound" means for each stage, see the table). **Green**: never.
  **Amber**: some of the time. **Red**: at least half of the time, so the
  stage limited the flow more often than not. 0.5 is the majority point of a
  fraction, not a value chosen to make a run look a particular way.
- **Backlog boxes.** Stages that hold work but have no bound that can be
  reached, or none that is measured. **Green**: empty. **Amber**: holding
  work. Never red, because nothing says when the backlog is too much.
- **The UPDATE channel** has no depth metric, only a count of the times the
  pump found it full. **Grey** while it was never found full in the last 5 s
  (the depth is unknown, so not green), **amber** once it was. Never red: how
  long it stayed full is not measured.
- **Grey**: no metric for this box, or no data (the box keeps its grey when
  its query returns nothing, rather than showing a colour it has not earned).
- **Arrows**: blue when something moved through them in the last 5 s, grey
  when nothing did; the label is the rate. **Dashed**: no metric. Arrows are
  not sized by rate: no stage has a bound in units of rate to scale against.
  An arrow's colour shows activity, so it is never taken from a signed
  change. Every arrow is a `rate()` of a counter except the one into the
  router's RIB → FIB box: gNMI gives the router's installed count (a gauge)
  and no add or remove counters, so that arrow is labelled "net Δ installed"
  with its sign (negative while withdrawing) and coloured by its absolute
  value. `observe_dashboards.rs` rejects a colour taken from `deriv()`,
  `delta()` or `idelta()` without `abs()`.
- **The event loop + state lock box** is coloured by **waiting for the lock,
  not by how long it was held**, and says so. A lock held 98 % of the time
  with nobody waiting is busy, not a blockage: the work that holds it is
  doing its job, and the stage that holds it shows its own saturation (the
  pump's box, during a full send). The box lists the hold, and the pump's
  share of it (`ironbgpd_state_lock_hold_seconds{kind="outbound_pump"}`,
  the same value as the pump's box), so a high hold is not mistaken for a
  contradiction; the management API box shows the RPCs' share.

Grafana thresholds are "at least", so "more than zero" is written as a step at
1e-9.

## Map of boxes and arrows to metrics

`up{job="ironbgpd"} == 1` appears in queries for counters and histograms
that ironbgpd creates only on their first event: `or sum(0 * (up{job="ironbgpd"} == 1))`
gives 0 while the daemon is scraped and has not seen the event, and nothing
(grey) while it is not scraped, so a missing series never reads as a healthy
zero. Socket fractions use the socket's own `Recv-Q` series the same way,
because `ss` omits `rwnd_limited` until it is non-zero. `… / 0` (NaN, shown
as "none") stands for a quantile of no samples.

| Key | Element | Query | Colour, and what red means |
|---|---|---|---|
| `in_wire` | arrow peer router → TCP receive buffer | `sum(rate(ironbgp_lab_tcp_bytes_received_total{node="speaker"}[5s]))` | bytes/s the speaker's kernel received from the router |
| `rcvbuf_bound` | TCP receive buffer (speaker kernel) | `max(rate(ironbgp_lab_tcp_limited_seconds_total{node="router",by="rwnd_limited"}[5s])) or max(0 * ironbgp_lab_tcp_recv_queue_bytes{node="router"})` | saturation: fraction of the time the router's sending was limited by the speaker's receive window (`ss` `rwnd_limited` on the router's socket). Red: the daemon read the peer too slowly half the time |
| `rcvbuf_recvq` | TCP receive buffer | `sum(ironbgp_lab_tcp_recv_queue_bytes{node="speaker"})` | text: bytes received, not yet read by the daemon |
| `session_bound` | session task (read): events [64] + held [64] | `max(rate(ironbgp_session_event_send_blocked_seconds_sum[5s])) or sum(0 * (up{job="ironbgpd"} == 1))` | saturation: seconds per second a session's events waited for room in its full channel (it stops reading the peer meanwhile). Recorded when a spell ends, so a spell in progress shows only at its end, and a spell longer than 5 s then reads above 100 %. Red: blocked half the time |
| `session_resets` | session task | `sum(ironbgp_session_event_backlog_resets_total) or sum(0 * (up{job="ironbgpd"} == 1))` | text: sessions reset because their events were not consumed, since start |
| `loop_in` | arrow shared event channel → event loop | `sum(rate(ironbgpd_event_loop_batch_events_sum[5s]))` | events/s the event loop took from the shared channel (batches cut short by a NOTIFICATION are not recorded) |
| `lock_waiting` | event loop + state lock | `(sum(rate(ironbgpd_state_lock_wait_seconds_sum[5s])) * (sum(rate(ironbgpd_state_lock_wait_seconds_count[5s])) - sum(rate(ironbgpd_state_lock_wait_seconds_bucket{le="5e-05"}[5s])) > bool 0)) or sum(0 * (up{job="ironbgpd"} == 1))` | saturation: seconds per second spent waiting for the state lock, by every call site. The lock admits one writer, so it is at its bound while it is held and someone waits; with one waiter at a time this is the fraction of time that was so, with more it is larger (an upper bound). Counted only when some wait in the window was longer than the lock histograms' first bucket, 50 µs: a shorter one cannot be told from taking a free lock (an idle daemon showed such waits). Recorded when the wait ends. Red: something waited for the lock half the time |
| `lock_busy` | event loop + state lock | `sum(rate(ironbgpd_state_lock_hold_seconds_sum{kind!~"grpc_read.*"}[5s])) or sum(0 * (up{job="ironbgpd"} == 1))` | text: fraction of time the lock was held for writing, by any call site |
| `loop_hold_p99` | event loop + state lock | `histogram_quantile(0.99, sum by (le) (rate(ironbgpd_state_lock_hold_seconds_bucket{kind="event_batch"}[5s]))) or sum(0 * (up{job="ironbgpd"} == 1)) / 0` | text: p99 of a batch's lock hold, against its 10 ms bound (`MAX_BATCH_HOLD`; the first event and the flush can exceed it) |
| `grpc_waiting` | management API (gRPC) | `(sum(rate(ironbgpd_state_lock_wait_seconds_sum{kind=~"grpc_.*"}[5s])) * (sum(rate(ironbgpd_state_lock_wait_seconds_count{kind=~"grpc_.*"}[5s])) - sum(rate(ironbgpd_state_lock_wait_seconds_bucket{kind=~"grpc_.*",le="5e-05"}[5s])) > bool 0)) or sum(0 * (up{job="ironbgpd"} == 1))` | backlog: mean number of RPCs waiting for the state lock, counted as for `lock_waiting`. Never red: nothing bounds or measures how many may wait; the API's own bounds (4 MiB requests, pages) have no metric when reached |
| `grpc_holding` | management API | `sum(rate(ironbgpd_state_lock_hold_seconds_sum{kind=~"grpc_.*"}[5s])) or sum(0 * (up{job="ironbgpd"} == 1))` | text: fraction of time RPCs held the lock (read holds can overlap) |
| `grpc_in` | arrow management API → state lock | `sum(rate(ironbgpd_state_lock_hold_seconds_count{kind=~"grpc_.*"}[5s])) or sum(0 * (up{job="ironbgpd"} == 1))` | lock acquisitions per second by RPCs (there is no per-RPC request rate) |
| `queue_owed` | outbound queue (per peer, family) | `sum(ironbgpd_bgp_outbound_pending_prefixes) + sum(ironbgpd_bgp_outbound_walk_prefixes_remaining)` | backlog: prefixes owed, pending plus what the table walk has left (an estimate from the table's size). Never red: one entry per prefix, it cannot overflow and makes nothing wait |
| `queue_pending` | outbound queue | `sum(ironbgpd_bgp_outbound_pending_prefixes)` | text: prefixes marked and not yet handed to the UPDATE channel |
| `queue_walk_left` | outbound queue | `sum(ironbgpd_bgp_outbound_walk_prefixes_remaining)` | text: about how many prefixes the walk has left |
| `queue_oldest` | outbound queue | `max(ironbgpd_bgp_outbound_oldest_pending_seconds)` | text: age of the oldest pending prefix |
| `pump_bound` | pump; also "by pump" in the event loop + state lock box | `sum(rate(ironbgpd_state_lock_hold_seconds_sum{kind="outbound_pump"}[5s])) or sum(0 * (up{job="ironbgpd"} == 1))` | saturation: fraction of time the pump held the lock. The pump does one pass at a time, so while it works it is at its bound. Red: busy half the time |
| `pump_hold_p99` | pump | `histogram_quantile(0.99, sum by (le) (rate(ironbgpd_state_lock_hold_seconds_bucket{kind="outbound_pump"}[5s]))) or sum(0 * (up{job="ironbgpd"} == 1)) / 0` | text: p99 of a pump pass's lock hold, against its 2 ms bound |
| `pump_out` | arrow pump → UPDATE channel | `sum(rate(ironbgpd_bgp_updates_sent_total[5s])) or sum(0 * (up{job="ironbgpd"} == 1))` | UPDATEs/s handed to the session's UPDATE channel (End-of-RIB excluded) |
| `chan_full` | per-peer UPDATE channel [16] | `sum(rate(ironbgpd_bgp_outbound_queue_full_total[5s])) or sum(0 * (up{job="ironbgpd"} == 1))` | times per second the pump found the channel full and left work owed. Grey at 0 (depth unknown), amber above; never red (see above) |
| `sndbuf_bound` | session writer + kernel send buffer | `max(avg_over_time((ironbgp_lab_tcp_notsent_bytes{node="speaker"} >= bool 65536)[5s:1s]))` | saturation: fraction of the 1 s samples with at least 64 KiB unsent in the kernel (`TCP_NOTSENT_LOWAT`, `link.rs`): the writer waits for the socket. Red: half the samples |
| `sndbuf_notsent` | writer + kernel send buffer | `sum(ironbgp_lab_tcp_notsent_bytes{node="speaker"})` | text: bytes written, not yet sent |
| `sndbuf_sendq` | writer + kernel send buffer | `sum(ironbgp_lab_tcp_send_queue_bytes{node="speaker"})` | text: bytes not yet acknowledged (sent or not) |
| `out_wire` | arrow kernel send buffer → peer router | `sum(rate(ironbgp_lab_tcp_bytes_acked_total{node="speaker"}[5s]))` | bytes/s the router acknowledged |
| `peer_bound` | peer router (reads) | `max(rate(ironbgp_lab_tcp_limited_seconds_total{node="speaker",by="rwnd_limited"}[5s])) or max(0 * ironbgp_lab_tcp_recv_queue_bytes{node="speaker"})` | saturation: fraction of the time the speaker's sending was limited by the router's receive window. Red: the router read slower than the daemon sent half the time; the narrow stage is the peer, as designed |
| `peer_recvq` | peer router | `sum(ironbgp_lab_tcp_recv_queue_bytes{node="router"})` | text: bytes the router received and has not read |
| `peer_bgp_cpu` | peer router | `sum(rate(ironbgp_lab_process_cpu_seconds_total{node="router",comm="Bgp-main"}[5s]))` | text: the router's BGP agent's CPU, in cores (100 % = one core) |
| `rtr_received` | router RIB → FIB (gNMI) | `sum(last_over_time(gnmic_bgp_prefixes_received[12h]))` | text: prefixes the router accepted from the speaker |
| `rtr_installed` | router RIB → FIB | `sum(last_over_time(gnmic_bgp_prefixes_installed[12h]))` | text: of those, installed |
| `rtr_not_installed` | router RIB → FIB | `sum(last_over_time(gnmic_bgp_prefixes_received[12h])) - sum(last_over_time(gnmic_bgp_prefixes_installed[12h]))` | backlog: accepted, not installed. Both counters refresh about every 2 s, separately, so it can read non-zero, either sign, for a refresh. A level, not a rate. Never red: no bound |
| `rtr_install_net` | label of the arrow peer router → router RIB → FIB ("net Δ installed") | `sum(deriv(last_over_time(gnmic_bgp_prefixes_installed[12h])[10s:1s]))` | text: net change of installed prefixes per second over 10 s, signed (negative while withdrawing). Not a throughput: adds and removes in the same window cancel |
| `rtr_install_activity` | colour of that arrow | `abs(sum(deriv(last_over_time(gnmic_bgp_prefixes_installed[12h])[10s:1s])))` | blue while the installed count is changing either way, grey while it is not |
| `probe_block` | probe | `max(ironbgp_lab_probe_last_seconds{op="block"})` | text: the latest cycle's block latency (`ironbgp-lab probe-exporter`, `src/live.rs`) |
| `probe_unblock` | probe | `max(ironbgp_lab_probe_last_seconds{op="unblock"})` | text: the latest unblock latency |
| `probe_ready` | probe | `min(ironbgp_lab_probe_ready)` | text: 1 while the exporter judges the run. The probe box is a measurement, not a stage: it has no bound, so no colour |

## Stages and arrows with no metric

Drawn grey or dashed. Each would need a daemon metric (later, small PRs; see
#667):

- **TCP receive buffer → session task**: bytes or messages the session read.
- **Session task's event channel and held events**: their depth. Only
  finished blocked spells are recorded, so a spell in progress is invisible
  until it ends.
- **Session task → forwarder, forwarder → shared channel, and the
  forwarder**: no rate, no backlog.
- **Shared event channel [256]**: its depth.
- **Session commands [8]**: depth, and refusals (`StartPeer` refused as
  busy).
- **Event loop → outbound queue**: prefixes marked per second.
- **Outbound queue → pump**: prefixes taken per second.
- **Per-peer UPDATE channel [16]**: its depth, and the time it spent full
  (only the number of times it was found full is counted).
- **UPDATE channel → session writer**: UPDATEs or bytes written.
- **Management API**: requests per second by RPC. (Refusals at its bounds are
  exported: `ironbgpd_grpc_requests_too_large_total`,
  `ironbgpd_management_requests_refused_total`.)
- **Watch streams and the arrow into them**: events published. (The backlog
  of route watchers, `ironbgpd_watch_routes_pending_prefixes`, and
  `WatchPeers` [1024] `DATA_LOSS` endings, `ironbgpd_watch_lagged_total`,
  are now exported, ADR-083.)
- **State lock waits in progress**: a wait is recorded when it ends, so the
  lock box shows a long wait only once it is over.

## How it was checked

**These runs, and the image at the top, used a debug build of ironbgpd.**
The lab's build command then left out `--build-arg CARGO_PROFILE=release`, so
the Dockerfile's debug default was used (a 240 MB binary; release is about
20 MB). The table below shows that the diagram's queries and thresholds
behave as described. Its pump and lock figures describe the debug build, not
the daemon: the pump "busy up to 98.6 %" here, and the pump hold p99 of
6.5 ms and 14.9 ms given with the pull request that added this diagram, are
not the daemon's behaviour. A release build, same host, sending 3M routes to
one fast reader, held the lock for p99 2.06–2.09 ms per pump pass, longest
2.42 ms. A release build sending 3M routes to BIRD is in
[the flow model's measured figures](../../docs/src/how/flow-model.md#measured-2026-12-06).
`just lab-soak` builds release.

2026-12-06, the observe lab (cEOS, since retired) on one x86-64 host with 32 CPUs, cEOS 4.32.0F. A
script ran every canvas query through Grafana's `/api/ds/query` once a
second, as the panel does, and applied each value's thresholds (227
samples, no query errors). In order:

| Phase | What changed on the diagram |
|---|---|
| idle (16 s) | every coloured box green; arrows grey but keepalives |
| `load --count 1000000 --range 100.64.0.0/10` (100 requests of 10,000), with 30 block/unblock cycles | management API and lock box amber for about half the samples (RPCs waited for the lock, at most 1.4 % of the time); pump amber (busy up to 15 %); outbound queue amber, up to 9,952 prefixes owed; peer router amber (window closed up to 3.4 %); arrows blue, up to 25 UPDATEs/s and 76 kB/s; router installs up to 16,000 prefixes/s |
| the router resets the session (`clear ip bgp`): a full resend of 1,000,000 routes, with 30 cycles | **pump red** in 7 samples (busy up to 98.6 %), outbound queue amber with up to 871,379 owed, peer router amber (window closed up to 9.7 %), UPDATE channel never found full, send buffer never at 64 KiB: the pump was the narrow stage, not the wire or the peer. Up to 198 UPDATEs/s, 709 kB/s acknowledged, 121,000 installs/s at the router |
| unload (100 requests) and after | amber as in the load; then green again |

The image at the top is the canvas rendered by `grafana-image-renderer`
during the resend. The renderer times out on a dashboard that refreshes every
second; give it `&refresh=5s` in the URL.

The probe exporter judged all 340 marks of the day's runs exactly as
`ironbgp-lab probe-judge` judged the same logs afterwards (same marks, no
latency differing), with no control probe lost and every health counter at 0.
The blocks it left unresolved were made while the session was down (the
target's route was gone already), as they should be.
