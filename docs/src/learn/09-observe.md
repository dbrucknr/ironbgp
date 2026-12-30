# 9. Watching it run

> **You'll need to know:** [the session](02-session.md) and
> [originating routes through the API](06-api-origination.md). You need a built
> `ironbgpd` and `ironbgp` (`cargo build -p ironbgpd -p ironbgp`)
> and `curl`. No router is needed.

**TL;DR**

- ironbgpd answers three questions: is it alive (`/livez`), should it be trusted with work (`/readyz`), and what is it doing (`/metrics`, logs, the CLI).
- "Ready" means the daemon itself is working. It does **not** mean any peer is up, or that a controller has replayed its routes.
- Check the router as well: the sender's view proves what was sent, never what the receiver accepted.

**What you'll be able to do after this**

- Start a daemon on your own machine with no router, and read its health, metrics and log.
- Say exactly what `/livez`, `/readyz` and each common metric establish, and what they do not.
- Use the `ironbgp` CLI to see peers and routes, and stream changes as they happen.
- Go from a symptom ("the router doesn't have my route") to the place to look.

## The picture: the dashboard of a car

Think of the daemon as a car and of its observability as the dashboard.

- **`/livez`** is "is the engine running?". If it says no, nothing else on
  the dashboard matters: the process is about to exit.
- **`/readyz`** is the row of warning lights. The engine can run with a light
  on. A *red* light (`not_ready`) means "don't drive this"; an *amber* one
  (`degraded`) means "you can drive, but something optional is broken".
- **Metrics** are the gauges: speed, fuel, temperature. They are numbers you
  graph and alert on.
- **The log** is the trip recorder: what happened, in order.
- **The CLI** is looking out of the window: you ask the daemon directly what
  it holds.

None of these tells you whether the car arrived. For ironbgp, "arrived"
means the router installed the route, and only the router can tell you that.

```text
                         ironbgpd
        ┌───────────────────────────────────────────────┐
        │                                               │
 curl ──┼─▶ :9180 /livez /readyz   (health record)      │  "engine running?
        │                                               │   warning lights?"
 curl ──┼─▶ :9179 /metrics         (Prometheus gauges)  │  "the gauges"
        │                                               │
 CLI  ──┼─▶ :50051 gRPC            (asks the daemon)    │  "look out of
        │                                               │   the window"
 stdout ◀─ log lines, filtered by RUST_LOG              │  "trip recorder"
        └───────────────────────────────────────────────┘
                              │ BGP
                              ▼
                           router  ◀── the only place that knows
                                       whether the route arrived
```

## Health: alive, ready, and what neither means

[Liveness and readiness](../glossary.md#liveness-and-readiness) are two
separate questions a supervisor asks a service. *Liveness* asks "should this
process be restarted?"; *readiness* asks "should work be sent to it?".

The health record lives in
[`crates/ironbgpd/src/supervision/health.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/supervision/health.rs).
`fn report` builds the answer every time it is asked:

- **live** is true while no failure has been recorded. A failure is
  recorded when a required task ends (`fn lose`) or startup fails; the
  process then exits with status 1, within about 2 seconds.
- **ready** is live, plus no reason in `not_ready`. The reasons are:
  `starting` (startup has not finished), `event_loop_unresponsive` (the event
  loop has not beaten its heartbeat for more than `EVENT_LOOP_STALL_AFTER`,
  10 seconds), any *required* condition that a probe reports, and
  `shutting_down` once a stop has been requested.
- **degraded** lists *optional* conditions. A degraded daemon is still
  ready.

The HTTP side is
[`crates/ironbgpd/src/supervision/http.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/supervision/http.rs),
`fn response`: only `GET` and `HEAD` of `/livez` and `/readyz` are served.
`/livez` answers 200 when `live`, `/readyz` answers 200 when `ready`, and
both answer 503 otherwise, with the same JSON body. Reading the record never
takes the routing state's lock (the comment on `struct Health` says so), so
a daemon whose event loop is stuck still answers, and can say it is stuck.

Which conditions are *required* depends on the configuration
(`struct Requirements`): the kernel route writer only with
`fib_required = true`, RPKI only with `reject_invalid = true`. What happens
when a long-lived task ends is decided in one place,
`fn policy` in
[`crates/ironbgpd/src/supervision/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/supervision/mod.rs):
losing the event loop, the command processor, the management API, the
kernel route writer, the health listener or the last BGP listener ends the
process; losing the metrics exporter or a peer's session task only degrades
it (a dead session task is replaced after a backoff,
[ADR-032](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-032--a-dead-session-task-is-a-lost-connection-and-is-replaced-after-a-backoff)).

**What ready does not mean.** The module comment of `health.rs` is explicit:
"Readiness says nothing about peers being Established, or about any
management client having replayed the routes it originates." A daemon with
every session down is ready. A daemon holding its sessions while it waits
for a controller's replay (chapter 6) is ready too. To watch those, use the
metrics below.

> **Subtle:** nothing inside ironbgpd restarts ironbgpd. A fatal
> failure ends the process with status 1; your service manager (systemd
> `Restart=on-failure`, a container restart policy) must start it again
> ([Health and monitoring](../deploy/health.md#liveness-and-readiness)).

## Metrics: the gauges

A [metric](../glossary.md#prometheus-metrics) here is a named number, with
optional labels such as `peer="192.0.2.2"`, published in the text format of
Prometheus, a widely used monitoring system that collects such numbers by
fetching them over HTTP ("scraping").

The endpoint is off unless `metrics_port` is set, and binds `127.0.0.1` by
default (`fn metrics_endpoint` and `fn announce` in
[`crates/ironbgpd/src/metrics_endpoint.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/metrics_endpoint.rs);
it logs a warning when it is bound to anything else, since the series name
every peer). The exporter is installed by `fn install` in
[`crates/ironbgpd/src/metrics.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/metrics.rs),
and every series is written by a small function in the same file. The ones
to learn first, with the function that sets each:

| Metric | Set by | Read it as |
|---|---|---|
| `ironbgpd_health_ready` | `fn publish_health` | 1 while `/readyz` would say 200 |
| `ironbgpd_health_unmet_requirement{reason}`, `ironbgpd_health_degraded{reason}` | `fn publish_health` | 1 while that red / amber light is on |
| `ironbgpd_bgp_session_up{peer}` | `fn on_session_established`, `fn on_session_terminated` | 1 while the session is Established |
| `ironbgpd_peer_condition{peer,condition}` | `fn set_peer_condition` | 1 while that is wrong with the peer: `peer_down`, no session for `peer_down_after`; `peer_flapping`, its sessions keep ending; `peer_not_taking_updates`, it has stopped acknowledging what it is sent; `peer_urgent_changes_waiting`, a single or urgent change is not getting out to it |
| `ironbgpd_bgp_session_without_capabilities{peer}` | `fn set_session_without_capabilities` | 1 while the session is up without BGP capabilities, which the peer refused: IPv4 unicast only |
| `ironbgpd_bgp_sessions_terminated_total{peer,reason}` | `fn on_session_terminated` | how sessions ended; `reason` is one of `unclean`, `notification`, `notification_sent`, `operator_stop`, `send_hold_timer_expired` (`fn termination_reason_label`) |
| `ironbgpd_bgp_originated_routes{afi}` | `fn update_originated_routes` | routes the API has asked this daemon to originate |
| `ironbgpd_originated_route_limit{afi}`, `ironbgpd_originated_routes_refused_total{afi}` | `fn init_originated_limit`, `fn on_originated_routes_refused` | the most routes the API may originate, when set, and the new routes refused at that limit |
| `ironbgpd_bgp_loc_rib_prefixes{afi}` | `fn set_loc_rib_sizes` | best routes held, per address family |
| `ironbgpd_bgp_adj_rib_out_prefixes{peer}` | `fn set_adj_rib_out` | routes in that peer's outbox |
| `ironbgpd_bgp_outbound_pending_prefixes`, `ironbgpd_bgp_outbound_oldest_pending_seconds` | `fn set_outbound_pending` | routes owed to a peer and not yet queued, and how long the oldest has waited |
| `ironbgpd_watch_routes_pending_prefixes` | `fn add_watch_routes_pending` | prefixes changed and not yet sent to `WatchRoutes` clients, over all of them: how far behind slow watchers are |
| `ironbgpd_log_lines_dropped_total{reason}`, `ironbgpd_log_queue_bytes` | `fn set_log_queue` | log lines lost, and bytes of them waiting, because standard output is not being read or cannot be written |
| `ironbgpd_panics_total` | `fn set_panics` | panics since the start, each one a defect and a line `ironbgpd panicked` in the log |
| `ironbgpd_sessions_held`, `ironbgpd_replay_incomplete` | `fn set_sessions_held`, `fn set_replay_incomplete` | the replay hold is on; `CompleteReplay` has not come yet. Both exist only when `replay_timeout` is set |
| `ironbgp_session_close_drain_expired_total` | the session crate | a stop wrote its NOTIFICATION but could not confirm the peer read it (chapter 7) |

`on_session_terminated` also zeroes the peer's Adj-RIB-In and Adj-RIB-Out
gauges, so a down session does not show yesterday's counts. The full list
and starter alerts are in [Health and monitoring](../deploy/health.md#metrics)
and the
[metrics reference](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#metrics-reference).

Note the gap between two of these gauges. `originated_routes` counts what
the daemon *accepted* from the API. `adj_rib_out_prefixes` counts what is in
a peer's outbox. Neither proves the router installed anything.

## Logs: the trip recorder

ironbgpd logs with the `tracing` crate. `fn main` in
[`crates/ironbgpd/src/main.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/main.rs)
installs a subscriber that writes to standard output, filtered by
`fn log_filter`. The `RUST_LOG` environment variable chooses what is printed;
**with `RUST_LOG` unset you see warnings and errors** (ADR-078), so the lines
below marked `info` need `RUST_LOG=info`.
`RUST_LOG=ironbgpd=debug,ironbgp_session=info` narrows by module. Set
`NO_COLOR=1` to drop the colour codes when you send the log to a file.

Lines worth recognising, and where each is written:

| Log message (`info` unless noted) | Written by |
|---|---|
| `daemon ready` | `crates/ironbgpd/src/supervision/mod.rs` |
| `holding BGP sessions: none is dialled or accepted until CompleteReplay …` | `crates/ironbgpd/src/daemon/replay.rs` |
| `session established` with `peer`, `peer_as`, `hold_time` (logged by default) | `fn on_established`, `crates/ironbgpd/src/daemon/peer.rs` |
| `session down` with `peer`, `reason`, `notification`, `routes` (`warn` unless the daemon was asked to stop it; logged by default) | `fn session_down`, `crates/ironbgpd/src/daemon/session_log.rs` |
| `NOTIFICATION received` / `NOTIFICATION sent` with `notification` (`warn`, or `info` for an administrative Cease sent; logged by default) | `crates/ironbgp-session/src/transport/mod.rs` |
| `stop requested: shutting down` with `signal`, `mode`, `deadline_secs` | `crates/ironbgpd/src/daemon/bootstrap.rs` |
| `ironbgpd stopped` (exit 0), `… Exit status 3` (`error`), `ironbgpd stopped without finishing within the deadline` (`error`, exit 1) | `fn exit_code`, `crates/ironbgpd/src/daemon/bootstrap.rs` |

The last row is worth memorising. A stop always ends with one of those
lines, and the line names the shutdown mode and what happened to sessions
and kernel routes. A process that ends with none of them did not stop: it
crashed, was killed, or lost a required task (the last line is then
`ironbgpd exiting`, with the task).

## The CLI: look out of the window

`ironbgp` talks to the daemon's gRPC management API, at
`http://127.0.0.1:50051` unless `--address` or `IRONBGP_ADDRESS` says
otherwise. Its commands, from `ironbgp --help`:

```text
Commands:
  peer       Inspect BGP peer sessions
  route      Query the Loc-RIB
  policy     Manage routing policies at runtime (soft reconfiguration)
  watch      Subscribe to live BGP events (streams to stdout; press Ctrl-C to stop)
  rpki       Inspect RPKI Route Origin Validation state (read-only in this release)
  dashboard  Live-updating TUI dashboard showing peers and routes (press q to quit)
  help       Print this message or the help of the given subcommand(s)
```

The ones you will use most:

- `ironbgp peer list`: one line per peer. `RCV` is routes received
  from the peer; `ACC` is Loc-RIB prefixes whose best path is from this peer
  (not "accepted by import policy": `prefixes_accepted` in
  [`crates/ironbgpd/src/grpc.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/grpc.rs)
  is the best-path win count); `ADV` is the peer's Adj-RIB-Out, routes
  selected to send, which can include some not yet handed to the session
  (`fn print_peer_table` in
  [`crates/ironbgp/src/output.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp/src/output.rs)).
- `ironbgp peer get <address>`: one peer in detail.
- `ironbgp route list-originated`: the routes this daemon originates. It
  also prints `daemon instance: <id>` on standard error, an identifier that
  changes each time the daemon starts, which is how a controller can tell
  that it is talking to a new process that has forgotten its routes
  (`crates/ironbgp/src/main.rs`).
- `ironbgp watch routes` and `ironbgp watch peers`: a snapshot
  (`CURRENT` lines), an `END_INITIAL` marker, then live changes until Ctrl-C
  (`enum WatchCommands` in
  [`crates/ironbgp/src/cli.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp/src/cli.rs)).
- `ironbgp dashboard`: the same, as a full-screen view; `q` quits.

## Symptom → where to look

| Symptom | Look first at | Then |
|---|---|---|
| `/livez` refuses or the process is gone | your service manager's record of the exit status; the last log lines | 1 = a failure or an incomplete stop; 3 = a `withdraw` stop that could not confirm a peer read its NOTIFICATION ([chapter 7](07-restart.md)) |
| `/readyz` is 503 | the `not_ready` list in its JSON | [reason codes](../deploy/health.md#reason-codes-you-are-most-likely-to-see) |
| Ready, but no route reaches the router | `ironbgp peer list`: is the session `Established`? | `ironbgpd_sessions_held`: is the daemon waiting for `CompleteReplay`? |
| Session Established, `ADV` is 0 | export policy (`export_default`; eBGP rejects by default, RFC 8212) | [chapter 5](05-outbound.md) |
| `ADV` counts the route, the router doesn't have it | the **router**: its import policy and its own counters | [tutorial: Deny the route with policy](../tutorials/containerlab/index.md#deny-the-route-with-policy) |
| A peer flaps | `ironbgpd_bgp_sessions_terminated_total` by `reason`; `session down` log lines | [Troubleshooting](../deploy/troubleshooting.md) |
| Routes owed to a peer pile up | `ironbgpd_bgp_outbound_oldest_pending_seconds` | [the flow model](../how/flow-model.md#how-to-find-a-blockage) |

## Exercises

These run on your own machine, with no router. Make a scratch directory and
put this file in it as `ironbgpd.toml`. The peer address is a
documentation address that will never answer, so the session stays down: that
is the point.

```toml
[daemon]
local_as     = 64496
bgp_id       = "192.0.2.1"
bgp_port     = 1179     # above 1023: no special privilege needed
grpc_port    = 50051
health_port  = 9180
metrics_port = 9179
fib_install  = false    # never touch this machine's routing table

[[peers]]
address        = "192.0.2.2"
remote_as      = 64497
import_default = "reject"
export_default = "accept"
```

### Exercise 1: alive, ready, and alone

Check the file, then start the daemon in one terminal (from the repository
root, or adjust the paths):

```sh
./target/debug/ironbgpd check ironbgpd.toml
NO_COLOR=1 RUST_LOG=info ./target/debug/ironbgpd ironbgpd.toml
```

**Predict:** the peer can never connect. What will `/readyz` say? What will
`ironbgp peer list` show? Then check, in a second terminal:

```sh
curl -s http://127.0.0.1:9180/readyz; echo
./target/debug/ironbgp peer list
curl -s http://127.0.0.1:9179/metrics | grep -E '^ironbgpd_(health_ready|bgp_session_up)'
```

<details><summary>Answer</summary>

`check` prints `ironbgpd.toml: ok (1 peer, 2 warnings)`: no limit on originated
routes, and no Graceful Restart, neither needed here. Then:

```text
{"status":"ok","live":true,"ready":true,"failed":[],"not_ready":[],"degraded":[]}
ADDRESS           REMOTE-AS  TYPE  STATE          UPTIME   RCV  ACC  ADV
192.0.2.2             64497  —     Idle                —     0    0    0
ironbgpd_health_ready 1
ironbgpd_bgp_session_up{peer="192.0.2.2"} 0
```

Ready, with its only session down. That is by design: `fn report` in
`supervision/health.rs` has no input about peers. If you alerted only on
`/readyz`, you would never learn the session is down; alert on
`ironbgpd_bgp_session_up == 0` as well.

The same holds while the daemon waits for a controller. Add
`replay_timeout = 30` under `[daemon]` and start it again: the log says
`holding BGP sessions: none is dialled or accepted until CompleteReplay or
the replay timeout`, `/readyz` still answers `"status":"ok"`, and the metrics
show `ironbgpd_sessions_held 1` and `ironbgpd_replay_incomplete 1`.

</details>

### Exercise 2: accepted is not sent

With the daemon still running, originate a route and read two gauges:

```sh
./target/debug/ironbgp route originate 203.0.113.10/32 --next-hop 192.0.2.1 --community 64496:666
curl -s http://127.0.0.1:9179/metrics | grep -E '^ironbgpd_bgp_(originated_routes|adj_rib_out_prefixes)'
```

**Predict** each value before you run it.

<details><summary>Answer</summary>

```text
Originated with next hop 192.0.2.1.
  no established peer has the route yet
note: ephemeral, lost when ironbgpd restarts
ironbgpd_bgp_originated_routes{afi="ipv4"} 1
ironbgpd_bgp_originated_routes{afi="ipv6"} 0
ironbgpd_bgp_adj_rib_out_prefixes{peer="192.0.2.2"} 0
```

The daemon accepted the route (`originated_routes` is 1, and it is in the
Loc-RIB), but no peer's outbox holds it, because no session is Established.
The CLI says so too: "no established peer has the route yet". A successful
API call means "accepted", not "sent", and certainly not "installed at the
router" (chapter 6 makes this precise).

</details>

### Exercise 3: watch a sign come down

In a second terminal, start a stream, then withdraw the route from a third:

```sh
./target/debug/ironbgp watch routes          # terminal 2; Ctrl-C to stop
./target/debug/ironbgp route withdraw 203.0.113.10/32   # terminal 3
```

**Predict** what terminal 2 prints, in order. Then look at the daemon's log
for the two API calls.

<details><summary>Answer</summary>

```text
CURRENT      203.0.113.10/32        via local
END_INITIAL
WITHDRAWN    203.0.113.10/32
```

The snapshot first (`CURRENT`, the route originated in exercise 2), the
`END_INITIAL` marker, then the live change. The daemon logs each API call
at `info`:

```text
INFO ironbgpd::grpc: OriginateRoute prefix=203.0.113.10/32
INFO ironbgpd::grpc: WithdrawOriginatedRoute prefix=203.0.113.10/32
```

</details>

### Exercise 4: how did it stop?

Stop the daemon with Ctrl-C (SIGINT, which the daemon treats exactly like
SIGTERM), then print its exit status: `echo $?`. **Predict** the last log
line and the status. Then add `shutdown_mode = "retain"` under `[daemon]`,
start and stop it again, and predict what changes.

<details><summary>Answer</summary>

```text
INFO ironbgpd::daemon::bootstrap: stop requested: shutting down signal=SIGINT mode=withdraw deadline_secs=5
INFO ironbgpd::daemon::shutdown: closing BGP sessions sessions=1 mode=withdraw
INFO ironbgpd::daemon::bootstrap: ironbgpd stopped signal=SIGINT sessions=Some(Closed { clean: 1, undelivered: 0, outstanding: 0, unconfirmed: 0 }) kernel=Some(Withdrawn { removed: 0, failed: 0 })
```

(the line also carries `elapsed_ms`), and `echo $?` prints `0`. With
`retain` the mode reads `mode=retain` and the kernel outcome is
`Retained { routes: 0, unapplied: 0 }`; the status is still 0.

The session counts as `clean` even though it never connected: `struct
Closed` in
[`crates/ironbgpd/src/shutdown/coordinator.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/shutdown/coordinator.rs)
counts a session that "had no connection to write it to" as clean. The
status comes from `fn exit_code` in `daemon/bootstrap.rs`: 0 when
`report.complete()`, 3 for a complete `withdraw` stop with an unconfirmed
peer, 1 otherwise. With no peer connected there is nothing to confirm, so
both modes exit 0 here. [Chapter 10](10-capstone.md) repeats this against a
real router, where the modes differ.

</details>

## You've got it if you can…

- Explain why an ironbgpd with every session down still answers `/readyz`
  with 200, and name the metric you would alert on instead.
- Name the three log lines a stop can end with, and the exit status each
  goes with.
- Given "the API call succeeded but the router has no route", list the three
  places you would look, in order.

## Go deeper

- [Health and monitoring](../deploy/health.md): every reason code, the
  metrics to graph first, and starter alerts.
- [Troubleshooting](../deploy/troubleshooting.md): symptoms in production.
- [Supervision, health and shutdown](../how/supervision.md): the task model.
- [The flow model](../how/flow-model.md): which gauge to read for a
  blockage.
- [Tutorial: BGP with ironbgp in containerlab](../tutorials/containerlab/index.md):
  the router's side of the same story.
