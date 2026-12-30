# Health and monitoring

> **You'll need to know:** what a [session](../glossary.md#session) and the
> [FIB](../glossary.md#fib) are, and the [configuration](configuration.md) settings
> `health_port` and `metrics_port`.

`ironbgpd` answers two HTTP questions: "is the process alive?" (`/livez`)
and "is it doing its job?" (`/readyz`), each with a list of reasons when the
answer is no. It also publishes Prometheus metrics for sessions, routes and
the kernel. Anything that can restart the daemon may act on
the first only; alert on the second and the third.

The authoritative lists are
[ARCHITECTURE.md, Supervision and health](https://github.com/dbrucknr/ironbgp/blob/main/ARCHITECTURE.md#supervision-and-health)
(every reason code) and
[crates/ironbgpd/README.md, Metrics reference](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#metrics-reference).

## Liveness and readiness

Enable with `health_port` (the container image expects `9180`); the listener
binds `health_address`, loopback by default, and is unauthenticated.

```sh
curl -s http://127.0.0.1:9180/livez
curl -s http://127.0.0.1:9180/readyz
```

| State | Meaning | `/livez` | `/readyz` |
|---|---|---|---|
| Live | nothing fatal has happened | 200 | — |
| Ready | live, startup complete, the event loop has made progress in the last 10 s, every requirement met | 200 | 200, `"status":"ok"` |
| Degraded | ready, with something optional impaired | 200 | 200, `"status":"degraded"` and the reasons |
| Not ready | a requirement is unmet, or the daemon is stopping | 200 | 503, `"status":"not_ready"` and the reasons |
| Failed | a required task was lost; the process exits with status 1 | 503 until it exits, after about 2 s at most | 503, `"status":"failed"` and the reasons |

Both endpoints return the same JSON, keeping unmet requirements
(`not_ready`) apart from optional impairments (`degraded`). `reason` values
are stable; `detail` is for people.

**Ready does not mean any peer is Established**, nor that the controller has
replayed its originated routes. A peer that stays down is a degraded reason
(`peer_down`), with status 200. Watch sessions with metrics too (below), and
replay with the `replay_timeout` hold
([PERSISTENCE.md](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/PERSISTENCE.md#holding-sessions-until-the-controller-has-replayed)).

**Do not restart the daemon because it is not ready.** A restart drops every
session and withdraws every originated route. By default the container image's
`HEALTHCHECK` therefore reports unhealthy only a daemon that has not started or
does not answer; `IRONBGP_HEALTHCHECK=ready` makes not ready unhealthy too, for
setups where nothing restarts an unhealthy container ([Container image](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#health-and-supervision)).

**Nothing restarts the daemon but you.** A lost required task ends the process
with status 1. Run it under systemd with `Restart=on-failure`, or a container
restart policy. Whatever `shutdown_mode` says, a router with Graceful Restart
keeps our routes as stale meanwhile, one without drops them, and installed
kernel routes stay until the next start removes them.
[If a required task is lost](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#if-a-required-task-is-lost)
says what peers are sent.

### Reason codes you are most likely to see

| Code | Kind | What it means | Where to look |
|---|---|---|---|
| `starting` | not ready | startup has not finished, or the event loop has not yet run | expected for a moment at every start |
| `shutting_down` | not ready | SIGTERM/SIGINT received | expected during a stop |
| `event_loop_unresponsive` | not ready | the event loop made no progress for 10 s (busy or stuck); the daemon stays live so that sessions are not dropped | lock-hold metrics below |
| `kernel_fib_journal_unwritable` | not ready (with `fib_install`) | kernel route changes cannot be recorded, so none are made: **the kernel is frozen** | [Troubleshooting](troubleshooting.md#fib-errors) |
| `kernel_fib_routes_not_applied` | not ready with `fib_required`, else degraded | some prefixes' latest kernel write failed, or another route blocks them | [Troubleshooting](troubleshooting.md#fib-errors) |
| `kernel_fib_tracking_unavailable` | not ready with `fib_required`, else degraded | the kernel route snapshot is not loaded, or is resynchronising: after a netlink error, or a link going down or an address being removed. If its detail says the table "was not read", no netlink socket could be opened at startup: routes are not selected or advertised, except through an IPv6 link-local next hop, until a restart that can open one | [Troubleshooting](troubleshooting.md#fib-errors) |
| `kernel_fib_unavailable` | degraded | `fib_required = false` and the route writer could not be opened: learned routes are selected and advertised, not installed. Next hops still resolve in the kernel table | [Troubleshooting](troubleshooting.md#fib-errors) |
| `rpki_data_unavailable` | not ready when RPKI rejects invalid routes | no usable validation data | |
| `rpki_cache_disconnected` | degraded | the RTR cache is unreachable; data is kept while still usable | |
| `rpki_client_stopped`, `rpki_reevaluation_stopped` | degraded (the process exits instead when RPKI rejects invalid routes) | the RTR client, or the task that re-evaluates imported routes after an RPKI change, has ended | |
| `bgp_listener_ipv4_down` / `bgp_listener_ipv6_down` | degraded; not ready when no BGP listener accepts | nobody can connect to us over that address family; we still dial, and sessions stay up. Either it could not be bound at startup or its task ended (until a restart), or it could not be bound again after a TCP MD5 key change (retried every 100 ms, and cleared when it is) | [Troubleshooting](troubleshooting.md) |
| `peer_session_task_dead` | degraded | a peer's session task died and is being replaced after a backoff (ADR-032) | |
| `metrics_exporter_down` | degraded | `/metrics` is gone | |
| `bmp_station_task_dead` | degraded | the task that reports to a BMP station has ended (a bug): that station hears nothing until a restart. A station that can't be reached is not this; see `ironbgpd_bmp_station_connected` | |
| `planned_restart_record_unwritable`, `_stuck`, `_not_a_file`, `_not_durable` | degraded | the planned-restart record of ADR-027 could not be used, so this start cleared the Forwarding State bit | [Troubleshooting](troubleshooting.md#degraded-start-after-a-planned-restart) |
| `replay_incomplete` | degraded | the replay timeout started the sessions and the controller has not called `CompleteReplay` since: [End-of-RIB](../glossary.md#end-of-rib) is withheld (ADR-062) | [Restart and persistence](../how/restart.md) |
| `restart_detection_unavailable` | degraded | the restart marker (`restart_marker`) could not be read, created or flushed, so this start cannot tell a restart from a first start: the first OPENs have the Restart State bit clear as a fallback, which breaks RFC 4724 §4.1 if this is a restart (#531). `ironbgpd_gr_restart_detection{state="unavailable"}` is 1 | [Troubleshooting](troubleshooting.md#degraded-start-after-a-planned-restart) |
| `originated_routes_near_limit` | degraded | a family has originated at least `originated_routes_warn_percent` (default 90) of `max_originated_routes_v4`/`_v6`. Nothing is wrong with the routes already originated, and the daemon stays ready; past the limit, new routes are refused (ADR-093) | [Troubleshooting](troubleshooting.md#near-the-limit-on-originated-routes) |
| `peer_down` | degraded | a configured peer has had no session for `peer_down_after` (default 60 s), or has never had one: nothing you announce reaches it. The detail names the peers and for how long. Sessions held by `replay_timeout` don't count until they are released | [Troubleshooting](troubleshooting.md) |
| `peer_flapping` | degraded | three of a peer's sessions have ended in the last 15 minutes, whether or not it is up now. It clears once fewer than three are that recent | the log's reason for each end; `ironbgpd_bgp_sessions_terminated_total` by `reason` |
| `peer_not_taking_updates` | degraded | a peer's session is up and its TCP has acknowledged nothing it was sent for 10 s: it has stopped reading, or is gone. Changes don't reach it. If it lasts, the session is closed after about 8 minutes (RFC 9687). Linux only. It can't show a router that has read a route and not acted on it | the router: is its BGP process running, and its CPU free? |
| `peer_urgent_changes_waiting` | degraded | a single or urgent change has waited 5 s to be handed to the peer's session. These go ahead of any load, so something is wrong, or more of them are made than the peer can take. A slow load alone never raises it | `peer_not_taking_updates` for the same peer; then the router's CPU, and how many changes are made a second |

A management call whose handler panics ends the process too (exit 1,
`management_handler_panicked`): what it was changing may be half-changed. The
ERROR line names the RPC and the panic, and
`ironbgpd_task_failures_total{task="management_handler"}` counts it (ADR-087).

Startup failures (exit 1, never ready) are coded
`management_server_bind_failed`, `health_listener_bind_failed`,
`no_bgp_listener`, `fib_writer_unavailable` and `fib_journal_unusable`.

## Metrics

Enable with `metrics_port` (conventionally `9179`). It binds
`metrics_address`, loopback by default, has no authentication, and its series
name every peer: firewall any wider address
([Where `/metrics` listens](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#where-metrics-listens)).

```sh
curl -s http://127.0.0.1:9179/metrics | grep '^ironbgpd_'
```

The ones to graph first:

| Metric | Labels | Read it as |
|---|---|---|
| `ironbgpd_health_ready` | — | 1 while `/readyz` would answer 200 |
| `ironbgpd_health_unmet_requirement` | `reason` | 1 while that requirement is unmet |
| `ironbgpd_health_degraded` | `reason` | 1 while that optional impairment holds |
| `ironbgpd_bgp_session_up` | `peer` | 1 while Established |
| `ironbgpd_bgp_session_without_capabilities` | `peer` | 1 while a session is up without BGP capabilities, because the peer refused them: IPv4 unicast only, no IPv6. `ironbgp peer get` says so too |
| `ironbgpd_bgp_sessions_terminated_total` | `peer`, `reason` | why sessions ended: `unclean`, `notification` (the peer sent one), `notification_sent`, `operator_stop`, `send_hold_timer_expired` |
| `ironbgp_session_malformed_attributes_total` | `peer`, `type_code`, `action` | malformed path attributes the decoder found in the peer's UPDATEs (RFC 7606), every one, also those [not logged](logging.md#malformed-updates). `type_code` is the attribute's number, or `other` for one the daemon does not know; `action` is `treat_as_withdraw`, `attribute_discard` or `session_reset`. No series until one is found |
| `ironbgpd_bgp_routes_refused_total` | `peer`, `reason` | announced routes that could not be used because of what their UPDATE said, every one, also those [not logged](logging.md#refused-routes-and-connections). `reason` is `missing_attribute` (RFC 7606 §3(d)), `as_zero` (RFC 7607), `as_set` (RFC 9774), `as_loop`, `confed_as_path` (RFC 5065 §5), `next_hop_invalid`, `next_hop_own_address` (RFC 4271 §6.3), `blackhole_denied` (RFC 7999 §3.3). Routes your import policy rejects are not among them. No series until the first |
| `ironbgpd_bgp_routes_not_sent_total` | `peer`, `afi`, `reason` | routes a rule kept from the peer, every one, also those [not logged](logging.md#routes-not-sent-or-not-installed). `reason` is `as_zero` (RFC 7607), `as_set` (RFC 9774), `peers_own_address` (the next hop is the peer's own address, RFC 4271 §5.1.3), `next_hop_required` (originated with a next hop the peer would not be sent), `too_large` (RFC 4271 §9.2) or `originator_unknown` (a defect: report it). A route decided again counts again. Routes your export policy rejects are not among them. No series until the first |
| `ironbgpd_bgp_route_refresh_requests_total` | `peer`, `family` | ROUTE-REFRESH requests answered (RFC 2918). Requests that come while the table is being sent again share one more pass |
| `ironbgpd_bgp_end_of_rib_received_total` | `peer`, `family` | End-of-RIB markers received, repeats included. One a session is usual |
| `ironbgp_session_connections_refused_total` | `peer`, `reason` | connections from a configured peer that did not become its session's, every one, also those [not logged](logging.md#refused-routes-and-connections). `reason` is `tcp_md5` (the listener does not hold the peer's key, or it had just changed), `ttl`, `already_established`, and for a second connection beside the session's own `open` (its first message was not an acceptable OPEN), `open_timeout`, `peer_notification` (the peer closed it with one) and `collision` (it lost, RFC 4271 §6.8). An occasional `collision` is normal. No series until the first |
| `ironbgp_session_unauthenticated_connections_total` | `peer` | inbound connections accepted without the TCP MD5 configured for the peer, because this host cannot enforce it and `tcp_md5_enforcement` is `best-effort` |
| `ironbgpd_bgp_adj_rib_in_prefixes` / `_adj_rib_out_prefixes` | `peer` | routes received from / sent to each peer |
| `ironbgpd_bgp_loc_rib_prefixes`, `ironbgpd_bgp_originated_routes` | `afi` | best routes; routes this daemon originates |
| `ironbgpd_management_requests_denied_total` | `reason` | management requests refused for who sent them: `no_certificate`, `unknown_client`, `read_only`. No series until the first |
| `ironbgpd_originated_route_limit` | `afi` | `max_originated_routes_v4`/`_v6`; no series for a family without a limit |
| `ironbgpd_originated_routes_refused_total` | `afi` | new routes refused because their call would have passed that limit |
| `ironbgpd_bgp_outbound_pending_prefixes`, `ironbgpd_bgp_outbound_oldest_pending_seconds` | `peer`, `afi` | routes owed to a peer and not yet queued, and how long the oldest has waited |
| `ironbgpd_watch_routes_pending_prefixes` | — | prefixes changed and not yet sent to `WatchRoutes` clients: how far behind slow watchers are |
| `ironbgpd_bgp_initial_export_seconds` | `peer`, `afi` | Established to [End-of-RIB](../glossary.md#end-of-rib) sent: how long a full send took |
| `ironbgpd_bgp_fib_routes_installed`, `_uninstalled`, `_blocked` | `afi` | routes held in the kernel, null routes included; selected routes it does not hold; of those, the ones another route stands in the way of. Uninstalled routes are still advertised. `_uninstalled` and `_blocked` have no series while `kernel_fib_unavailable` holds |
| `ironbgpd_bgp_fib_displacement_removals_requested_total` | `afi` | learned routes the kernel was asked to remove because an originated route was selected over them |
| `ironbgpd_bgp_fib_journal_failing` | — | 1 while the journal cannot be written |
| `ironbgpd_bgp_fib_write_failures_total` | `afi`, `op` | kernel writes that failed, retries included |
| `ironbgpd_bgp_fib_failures_total` | `afi`, `reason` | routes that could not be installed or removed, each when it starts to fail, also those [not logged](logging.md#routes-not-sent-or-not-installed). `reason` is `blocked` (another route holds the prefix), `refused` (by the kernel), `unresolved` or `this_host` (the next hop; no write is tried), `blackhole`, `withdraw`, `withdraw_blackhole`, `shutdown`, `left_behind` (a previous run's route, at startup) |
| `ironbgpd_fib_snapshot_losses_total`, `ironbgpd_fib_snapshot_resyncs_total` | — | notifications of kernel route changes lost; complete reads of the kernel table that made up for it, or that a link going down called for, the first at startup included |
| `ironbgpd_fib_snapshot_checks_total` | `result` | periodic comparisons of the daemon's copy of the kernel table with the kernel. `diverged`: they differed though nothing reported a loss, and the table was read again. `inconclusive`: the table was changing. `failed`: it could not be read. Otherwise `matched` |
| `ironbgpd_sessions_held`, `ironbgpd_replay_timeouts_total` | — | the replay hold is on; the hold ended by timeout instead of `CompleteReplay` |
| `ironbgpd_replay_incomplete`, `ironbgpd_replay_incomplete_seconds` | — | 1 until the controller calls `CompleteReplay`, and for how long: [End-of-RIB](../glossary.md#end-of-rib) is withheld meanwhile, also after the timeout has started the sessions |
| `ironbgpd_sidecar_write_failures_total` | — | API changes in effect but not saved |
| `ironbgpd_log_lines_dropped_total` | `reason` | log lines lost: `queue_full` (standard output not read, or too slowly), `write_failed` (closed pipe, full disk). The log has a gap; routing is not affected ([When the log is not read](logging.md#when-the-log-is-not-read)) |
| `ironbgpd_rib_shared_attribute_sets` | `kind` | distinct community-and-similar attribute sets held once and shared by the routes that carry them, `received` and `originated`. Follows the variety of routes held, not their number; back to its earlier level within 9 heartbeats once withdrawals or a peer's removal stop and every peer has been sent the change (within about 72 of that, at most, when a peer was slow to read). Growth at rest is a leak |
| `ironbgpd_rib_stored_routes` | `table` | routes stored, IPv4 and IPv6 together: `adj_rib_in`, received from all peers, and `loc_rib`, every candidate, those this daemon originates included |
| `ironbgpd_rib_attribute_records` | — | distinct sets of path attributes those routes share. Follows the variety of routes held, not their number: for routes originated alike, one. Back to its earlier level once routes are withdrawn; growth at rest is a leak |
| `ironbgpd_rib_peer_slots` | `afi`, `state` | Loc-RIB peer indices: `in_use`, peers holding a route now, and `allocated`, the most that have at once. `in_use` returns to its earlier level once a removed peer's routes are withdrawn; `allocated` never exceeds the configured peers plus one (local origin) |
| `ironbgpd_memory_allocated_bytes` | — | memory the daemon is using: allocated and not freed. Follows the routes held, and goes up during a load; growth at rest, with the same routes, is a leak |
| `ironbgpd_memory_resident_bytes` | — | physical memory the process holds: the above, freed memory the allocator has not given back, code and thread stacks. If this rises and `ironbgpd_memory_allocated_bytes` does not, freed memory is being kept and nothing leaks. Linux only |
| `ironbgpd_log_queue_bytes` | — | log lines waiting to be written: near 0 unless standard output is not being read |
| `ironbgpd_panics_total` | — | panics since the start, each a defect: alert on any. One that ends the process may be gone before it is scraped ([Panics](logging.md#panics)) |
| `ironbgpd_bgp_ipv6_next_hop_missing` | `peer` | 1 while a session that negotiated IPv6 unicast has no IPv6 next hop of ours to be sent (no global session address and no `local_ipv6`, ADR-076): IPv6 routes that need one are not sent to it |
| `ironbgpd_bgp_ipv4_next_hop_missing` | `peer` | 1 while a session that negotiated IPv4 unicast has no IPv4 local address of ours (a session over IPv6): IPv4 routes that need our address as next hop are not sent to it. The BGP Identifier is not used in its place (ADR-076, #686) |
| `ironbgpd_rpki_answer_records`, `ironbgpd_rpki_answer_records_limit` | — | the most records one RTR answer has carried since start, and the most it may (`max_answer_records`); past it an answer is refused |
| `ironbgpd_task_failures_total` | `task` | long-lived tasks lost |
| `ironbgpd_bgp_listener_bind_failures_total` | `afi` | failed attempts to bind the BGP listener again after a TCP MD5 key change, about ten a second while it lasts. Also shows an outage too short for `ironbgpd_health_degraded`, which is refreshed once a second |
| `ironbgpd_bgp_accept_errors_total` | `afi` | failed accepts on a BGP listener that is up, for example at the process's descriptor limit |
| `ironbgpd_session_command_queue_full_total` | `peer` | commands from the daemon (a start, a reset, a removal) that found the queue of the peer's session full and wait for the session to take them. More than a rare one means the session is stuck: [Troubleshooting](troubleshooting.md#a-removed-peer-stays-listed) |
| `ironbgpd_bgp_inbound_connections_dropped_total` | `peer` | connections from the peer closed because that queue was full |
| `ironbgpd_state_lock_hold_seconds`, `ironbgpd_state_lock_wait_seconds` | `kind` | histograms of how long the routing state was held and waited for |

Not every series exists from the start:

- A configured peer has `ironbgpd_bgp_session_up`, `_session_without_capabilities`,
  `_adj_rib_in_prefixes` and `_adj_rib_out_prefixes` at zero from the moment it is configured. Its
  other series (terminations, UPDATE counts, outbound backlog,
  `ironbgpd_bgp_ipv6_next_hop_missing`, …) appear with the first event that
  sets them. When a peer is removed, all its series are removed with it; if it is added again,
  its counters start from zero.
- `ironbgpd_sessions_held`, `ironbgpd_replay_incomplete` and
  `ironbgpd_replay_incomplete_seconds` exist only when `replay_timeout` is
  set; without it there is no hold and no series. An alert on them is silent,
  not firing, on a daemon without the hold.
- `ironbgpd_health_degraded` and `ironbgpd_health_unmet_requirement` have a
  series for every condition from the start.

### Alerts to start from

```promql
# Not ready (page)
ironbgpd_health_ready == 0

# Which requirement, and which impairment
ironbgpd_health_unmet_requirement == 1
ironbgpd_health_degraded == 1

# A peer has been down for `peer_down_after`, its sessions keep ending, it has
# stopped reading, or changes do not get out to it (the `condition` label says which)
ironbgpd_peer_condition == 1

# A session is down now, a reconnect included
ironbgpd_bgp_session_up == 0

# A session is up but carries IPv4 unicast only: the peer refused capabilities
ironbgpd_bgp_session_without_capabilities == 1

# A peer sends malformed attributes: its routes may be withdrawn. The second
# half catches the first ones, which create the series (increase() sees no rise)
increase(ironbgp_session_malformed_attributes_total[15m]) > 0
  or (ironbgp_session_malformed_attributes_total
        unless ironbgp_session_malformed_attributes_total offset 15m)

# The kernel is frozen: changes cannot be recorded (treat as a forwarding fault)
ironbgpd_bgp_fib_journal_failing == 1

# Kernel writes failing
rate(ironbgpd_bgp_fib_write_failures_total[5m]) > 0

# The copy of the kernel table that next hops resolve in was wrong, and nothing
# had said so. It is repaired; the log names a prefix
increase(ironbgpd_fib_snapshot_checks_total{result="diverged"}[1h]) > 0

# A peer is owed routes that have waited too long, and not because of its own
# send_rate_limit (more than half of the last minute was spent waiting for that)
ironbgpd_bgp_outbound_oldest_pending_seconds > 5
  unless on (instance, peer) rate(ironbgpd_bgp_send_rate_limited_milliseconds_total[1m]) > 500

# A peer has been held back by its send_rate_limit nearly all of the last 10
# minutes: longer than a full load should take (use your own time)
rate(ironbgpd_bgp_send_rate_limited_milliseconds_total[10m]) > 900

# Sessions started without the controller's replay
increase(ironbgpd_replay_timeouts_total[1h]) > 0

# End-of-RIB still withheld long after the sessions started: the controller
# has not called CompleteReplay (peers keep stale routes until it does)
ironbgpd_replay_incomplete == 1 and ironbgpd_sessions_held == 0

# API changes not saved: a restart would undo them
increase(ironbgpd_sidecar_write_failures_total[1h]) > 0

# Originations refused at max_originated_routes_v4/_v6 (page: these blocks are
# not in place), and a table near the limit
increase(ironbgpd_originated_routes_refused_total[5m]) > 0
ironbgpd_bgp_originated_routes / ironbgpd_originated_route_limit >= 0.9

# The RTR cache's answers have come within a quarter of max_answer_records:
# raise it before one is refused (ADR-077)
ironbgpd_rpki_answer_records / ironbgpd_rpki_answer_records_limit >= 0.75
```

**Don't let `/readyz` restart the daemon.** It is for alerting and for a load
balancer or an operator to read. A restart withdraws every originated route, or
leaves them to the router's Graceful Restart timers, and cures none of the
degraded reasons. A degraded daemon answers `200`.

The thresholds are starting points, not tested recommendations. For a peer with a
[`send_rate_limit`](send-rate-limit.md#after-you-set-it), set the 10 minutes to more than
a full load takes at the limit. Also alert on
the process exiting (from your supervisor), since a required task's loss ends
it. More queries:
[Useful PromQL queries](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#useful-promql-queries).

## Logs

The daemon writes its log to standard output, one line per event. With
`RUST_LOG` unset or empty it logs **WARN and above, the session lines**
(each session established or ended, each NOTIFICATION sent or received, at
INFO or WARN) **and a summary of what the API changed in the originated
routes** (at most one INFO line every 10 s): the lines that ask you to act or check something (an
unconfirmed NOTIFICATION delivery at a `withdraw` stop, a peer with no IPv6
next hop, an RTR answer near `max_answer_records`, a configuration warning),
every error, and what your sessions are doing. Until issue #489 the default
was ERROR only, and those warnings were lost unless `RUST_LOG` was set.

`RUST_LOG` replaces the default when it names at least one directive:
`RUST_LOG=info` adds startup, stop and Graceful Restart lines, and
`RUST_LOG=info,ironbgpd=debug` more. A per-crate filter such as
`ironbgpd=info` logs only that crate, at that level and above.

No INFO line is written per route, per received UPDATE or per management
call (issue #258), so `RUST_LOG=info` is safe at any table size. DEBUG is not:
it writes a line per UPDATE, per origination call and per route originated or
withdrawn. Under systemd the log reaches syslog through the journal, each line
with its level as its priority. A run of failed kernel
installs (for example without `CAP_NET_ADMIN`) is logged at WARN once per
route. Levels, field names and filter recipes: [Logging](logging.md). The
decisions are
[ADR-078](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-078--with-rust_log-unset-the-daemon-logs-warn-and-above)
and
[ADR-079](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-079--logging-conventions-session-lines-on-by-default-nothing-per-route-or-per-message-above-debug).

## Stopping

SIGTERM and SIGINT are the same request; a second one ends the daemon at once
with status 1. Within `shutdown_deadline` (default 5 s, at most 300) the
daemon: answers `/readyz` with 503 (`shutting_down`), refuses API changes,
stops reading events, closes every session (normally with a Cease
NOTIFICATION), then handles its kernel routes per `shutdown_mode`:

| `shutdown_mode` | Kernel routes | A [Graceful Restart](../glossary.md#graceful-restart) peer |
|---|---|---|
| `withdraw` (default) | every route the daemon installed is removed | is told to flush our routes |
| `retain` | pending changes applied, routes left in place until the next start removes them | keeps our routes as stale until we return or its timers expire |

Each closed connection is then read until the peer ends its side, which it does
once it has read the NOTIFICATION, until 250 ms before `shutdown_deadline`. A
peer that has not by then may not have read it, and a Graceful Restart peer that
sees the connection reset instead keeps our routes as stale until its restart
timer ends. The daemon logs `close drain expired, NOTIFICATION delivery not
confirmed` and counts `ironbgp_session_close_drain_expired_total`. A router
busy with a large table can take seconds to read a Cease: give it a
`shutdown_deadline` that covers it, and keep the service manager's stop timeout
(systemd `TimeoutStopSec`, a container runtime's stop timeout) above that, with
2 s to spare: that is how long a stop then waits for its last log lines to be
read, if nobody is reading them.

| Exit status | Meaning |
|---|---|
| 0 | Every step finished in time, and every peer ended its side (or the mode is `retain`) |
| 1 | Something was not done: a NOTIFICATION not written, a session still closing, a kernel route not removed or a kernel change not applied, or time ran out. Also a second SIGTERM or SIGINT |
| 3 | A `withdraw` stop that did everything else, but a peer had not ended its side by the deadline: it may still hold our routes as stale. Proposed (ADR-075), pending the owner's veto |

The full sequence, the
NOTIFICATION each kind of peer gets, and what a stop does not cover (SIGKILL,
a crash, a lost task):
[Stopping ironbgpd](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#stopping-ironbgpd).
To have the router keep our routes: [Set up Graceful Restart](graceful-restart.md).
Planned restarts and upgrades:
[Pilot, Planned restart and upgrade](pilot.md#planned-restart-and-upgrade).
