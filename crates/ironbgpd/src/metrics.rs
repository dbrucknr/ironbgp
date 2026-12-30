// crates/ironbgpd/src/metrics.rs — Prometheus instrumentation.
//
// Metrics exposed at `GET /metrics` on `[daemon] metrics_address:metrics_port`
// (loopback unless configured; see `metrics_endpoint`):
//
//   Gauges
//     ironbgpd_bgp_session_up{peer}                              — 1 while established
//     ironbgpd_bgp_session_without_capabilities{peer}            — 1 while established by an OPEN without capabilities, which
//                                                                      the peer had refused (ADR-107): IPv4 unicast only
//     ironbgpd_bgp_session_established_timestamp_seconds{peer}   — Unix timestamp of last establishment
//     ironbgpd_bgp_adj_rib_in_prefixes{peer}                     — routes received from peer
//     ironbgpd_bgp_adj_rib_out_prefixes{peer}                    — routes advertised to peer
//     ironbgpd_bgp_loc_rib_prefixes{afi}                         — best-path routes in Loc-RIB
//     ironbgpd_bgp_originated_routes{afi}                        — self-originated routes present in Loc-RIB
//     ironbgpd_originated_route_limit{afi}                       — `[daemon] max_originated_routes_v4`/`_v6`, the most routes
//                                                                  the management API may originate (ADR-093; no series for
//                                                                  a family without a limit)
//     ironbgpd_originated_routes_refused_total{afi}              — new routes not originated because their call would have
//                                                                  passed the family's limit; the call is refused whole
//     ironbgpd_bgp_fib_routes_installed{afi}                     — routes currently installed in the kernel FIB
//     ironbgpd_bgp_fib_routes_uninstalled{afi}                   — selected routes the kernel does not hold
//     ironbgpd_bgp_fib_routes_blocked{afi}                       — of those, ones another source's route stands in the way of
//     ironbgpd_bgp_fib_displacement_removals_requested_total{afi} — learned routes the kernel was asked to remove because an
//                                                                  originated route was selected over them (ADR-109)
//     ironbgpd_bgp_fib_journal_failing                           — 1 while the route journal cannot be written
//     ironbgpd_management_connections                            — management connections open now, of `[daemon.management]
//                                                                  max_connections`; those still starting are not counted
//     ironbgpd_gr_restart_detection{state}                       — 1 for whether the restart marker told a restart from a first start (#531)
//     ironbgpd_sessions_held                                     — 1 while BGP sessions are held for the controller's replay
//                                                                      (no series when `replay_timeout` is off)
//     ironbgpd_replay_incomplete                                 — 1 from the start of the hold until `CompleteReplay`: while
//                                                                      it is 1, End-of-RIB is withheld (ADR-062). With
//                                                                      sessions_held 0, the replay timeout started the sessions
//                                                                      and the daemon is still waiting (no series when
//                                                                      `replay_timeout` is off)
//     ironbgpd_replay_incomplete_seconds                         — how long it has waited for `CompleteReplay`, from the start
//                                                                      of the hold; 0 once it came. Refreshed each heartbeat
//     ironbgpd_bgp_ipv6_next_hop_missing{peer}                    — 1 while the session is established with IPv6 unicast and
//                                                                      this daemon has no IPv6 next hop to give the peer
//                                                                      (ADR-076): IPv6 routes that need one are not sent to it
//     ironbgpd_bgp_ipv4_next_hop_missing{peer}                    — 1 while the session is established with IPv4 unicast over a
//                                                                      session with no IPv4 local address (ADR-076, #686): IPv4
//                                                                      routes that need this daemon's address are not sent to it
//     ironbgpd_rib_shared_attribute_sets{kind}                   — distinct rare-attribute sets (communities and the like)
//                                                                      held once and shared by every route that carries one
//                                                                      (kind: received|originated; ADR-025, ADR-104). Returns
//                                                                      to its earlier level within 9 heartbeats of the last
//                                                                      table letting go of a set (72 at most).
//                                                                      Refreshed each heartbeat
//     ironbgpd_rib_stored_routes{table}                          — routes stored, both families: table=adj_rib_in, every
//                                                                      peer's received routes; table=loc_rib, every
//                                                                      candidate, originated ones included. Refreshed each
//                                                                      heartbeat
//     ironbgpd_rib_attribute_records                             — distinct attribute records those routes share
//                                                                      (ADR-113), counting each until its last holder lets
//                                                                      go. Returns to its earlier level once the routes that
//                                                                      used them are withdrawn. Refreshed each heartbeat
//     ironbgpd_rib_peer_slots{afi, state}                        — Loc-RIB peer indices (ADR-105): state=in_use, peers
//                                                                      holding a candidate now; state=allocated, the most
//                                                                      that have at once. In use returns to its earlier
//                                                                      level once a removed peer's routes are gone;
//                                                                      allocated never passes the peers configured, plus
//                                                                      one for local origin. Refreshed each heartbeat
//     ironbgpd_rpki_answer_records                               — the most records one answer from the RTR cache has
//                                                                      staged since the daemon started (ADR-077): completed
//                                                                      answers, and an unfinished one when it crossed three
//                                                                      quarters of the limit or was refused. Refreshed each
//                                                                      heartbeat; no series without `[daemon.rpki]`
//     ironbgpd_rpki_answer_records_limit                         — `[daemon.rpki] max_answer_records`, the most one answer
//                                                                      may carry. Alert on answer_records / limit >= 0.75
//     ironbgpd_bgp_outbound_pending_prefixes{peer, afi}           — prefixes owed to the Established session, not yet
//                                                                      handed to its UPDATE queue (#281)
//     ironbgpd_bgp_outbound_oldest_pending_seconds{peer, afi}     — how long the oldest of them has waited (0 if none);
//                                                                      refreshed at each pump and heartbeat
//     ironbgpd_watch_routes_pending_prefixes                     — prefixes changed and not yet sent to `WatchRoutes`
//                                                                      subscribers, summed over them (ADR-083): the backlog
//                                                                      of slow watch clients. Each is bounded by twice the
//                                                                      table, however fast it changes
//     ironbgpd_bmp_station_connected{station}                    — 1 while the daemon is connected to that BMP station
//                                                                      (ADR-121). No series without a `[[bmp_station]]`
//     ironbgpd_bmp_station_dump_complete{station}                — 1 once the station has been sent all there was when it
//                                                                      connected, End-of-RIB included; 0 while it is not
//                                                                      connected or still being sent it (ADR-121)
//     ironbgpd_bmp_station_pending_prefixes{station}             — prefixes changed and not yet sent to that station:
//                                                                      at most twice the table, however fast it changes
//     ironbgpd_log_queue_bytes                                   — log lines waiting to be written to standard output, in
//                                                                      bytes (ADR-094): stays up while nobody reads it.
//                                                                      Refreshed each heartbeat
//     ironbgpd_start_time_seconds                                — when the daemon started, Unix time: a change is a restart
//     ironbgpd_memory_allocated_bytes                            — memory the daemon has allocated and not freed. Growth
//                                                                      at rest is a leak. Refreshed each heartbeat; no
//                                                                      series in a heap-profiling build
//     ironbgpd_memory_resident_bytes                             — physical memory the process holds (VmRSS): what is in
//                                                                      use, freed memory the allocator has kept, code and
//                                                                      stacks. Refreshed each heartbeat; Linux only
//     ironbgpd_bgp_outbound_walk_prefixes_walked{peer, afi}       — prefixes the session's current pass over the table
//                                                                      (initial update, refresh, re-evaluation) has visited
//     ironbgpd_bgp_outbound_walk_prefixes_remaining{peer, afi}    — about how many it has left (table size now less
//                                                                      visited); both 0 while no pass is under way
//
//     ironbgpd_bgp_send_rate_limited_milliseconds_total{peer}     — counter, time routes for the peer waited only for its
//                                                                      `send_rate_limit` (ADR-123). Its rate / 1000 is the
//                                                                      part of the time spent waiting. No series without one
//
//   Histograms (control-plane stall instrumentation — PRODUCTION_READINESS.md PR-1)
//     ironbgpd_state_lock_wait_seconds{kind}                     — time queued for the DaemonState lock
//     ironbgpd_state_lock_hold_seconds{kind}                     — time the guard was held; kind names the call site
//                                                                      (event_batch|rpki_reeval|rpki_install|fib_change|fib_recompute|gr_deadline|
//                                                                       selection_deferral|selection_step|max_prefix_idle|mrai|outbound_pump|
//                                                                       outbound_heartbeat|grpc_* writes|grpc_read_* reads);
//                                                                      buckets from 50 µs to 30 s, finer around a few ms.
//                                                                      A management batch is one sample per hold
//                                                                      (grpc_originate_batch, grpc_withdraw_batch,
//                                                                      grpc_originate_urgent, grpc_withdraw_urgent, and
//                                                                      grpc_originate_batch_check reads; ADR-064), so the
//                                                                      count is its holds and each sample one hold's time
//     ironbgpd_event_loop_batch_events                           — events coalesced under one `event_batch` lock hold
//     ironbgp_session_event_send_blocked_seconds{peer}           — how long a session's events waited for room in its full
//                                                                      event channel. The task is not parked: it holds the events,
//                                                                      stops reading the peer and keeps its timers (KEEPALIVEs
//                                                                      continue). One sample per episode (count = times blocked;
//                                                                      absent while never blocked)
//     ironbgp_session_keepalive_lateness_seconds{peer}           — how long past due the keepalive timer was serviced
//     ironbgpd_bgp_initial_export_seconds{peer, afi}              — Established to End-of-RIB sent: the initial dump
//                                                                      (RFC 4724 §2), deferral included (§4.1)
//     ironbgpd_bgp_mrai_hold_seconds{peer}                       — how long each announcement MRAI held back (RFC 4271
//                                                                      §9.2.1.1, `advertisement_interval`) waited before its
//                                                                      release, one sample per destination released. No series
//                                                                      for a peer nothing was held for
//
//   Health (see `supervision`)
//     ironbgpd_peer_condition{peer, condition}    — gauge, 1 while that is wrong with the peer (ADR-124):
//                                                   condition=peer_down|peer_flapping|
//                                                   peer_not_taking_updates|
//                                                   peer_urgent_changes_waiting
//     ironbgpd_health_ready                       — gauge, 1 while `/readyz` would pass
//     ironbgpd_health_degraded{reason}            — gauge, 1 while that optional impairment holds
//     ironbgpd_health_unmet_requirement{reason}   — gauge, 1 while that requirement is unmet (not ready)
//     ironbgpd_task_failures_total{task}          — counter, long-lived tasks lost
//     ironbgpd_task_restarts_total{task}          — counter, lost tasks replaced (only peer_session: ADR-032)
//
//   Counters
//     ironbgpd_fib_snapshot_losses_total                         — times notifications of kernel route changes were lost
//     ironbgpd_fib_snapshot_resyncs_total                        — complete reads of the kernel table, the first included
//     ironbgpd_fib_snapshot_checks_total{result}                 — comparisons of the snapshot with the kernel (ADR-114);
//                                                                      result: matched|diverged|inconclusive|failed. No
//                                                                      series of these three off Linux
//     ironbgpd_bgp_sessions_established_total{peer}
//     ironbgpd_bgp_sessions_terminated_total{peer, reason}       — reason: unclean|notification|notification_sent|
//                                                                      operator_stop|send_hold_timer_expired
//                                                                      (`termination_reason_label`)
//     ironbgpd_bgp_updates_received_total{peer}
//     ironbgpd_bgp_updates_sent_total{peer}                       — UPDATEs handed to the session, End-of-RIB excluded:
//                                                                      the send progress of a dump
//     ironbgpd_bgp_mrai_held_total{peer}                         — destinations whose announcement MRAI held back (RFC 4271
//                                                                      §9.2.1.1): each counts once per hold, however many
//                                                                      selections it collapses. No series until one is held
//     ironbgpd_bgp_outbound_queue_full_total{peer}                — times work was left waiting for room in the session's
//                                                                      UPDATE queue (back-pressure, not an error)
//     ironbgpd_bgp_stale_withdrawals_deferred_total{peer, afi}    — withdrawals of routes a peer may hold stale (RFC 4724
//                                                                      §4.2) left to End-of-RIB: the session's family owed
//                                                                      STALE_WITHDRAWALS_MOST already (#703, ADR-103)
//     ironbgpd_bgp_fib_write_failures_total{afi, op}             — op: install|blackhole|withdraw|withdraw_blackhole
//     ironbgpd_bgp_fib_failures_total{afi, reason}               — routes that started to fail in the kernel, one for each
//                                                                      event the log tells of (#651), where write_failures
//                                                                      counts attempts; reason: blocked|refused|unresolved|
//                                                                      this_host|blackhole|withdraw|withdraw_blackhole|
//                                                                      shutdown|left_behind
//     ironbgpd_bgp_import_policy_rejected_total{peer}            — routes rejected by import policy (excludes RFC 7999 BLACKHOLE)
//     ironbgpd_bgp_unnegotiated_family_discarded_total{peer, family, kind}
//                                                                    — parts of received UPDATEs discarded because their
//                                                                      address family was not negotiated (ADR-057): one per
//                                                                      NLRI/Withdrawn Routes field, MP_REACH_NLRI,
//                                                                      MP_UNREACH_NLRI or End-of-RIB. family: ipv4_unicast|
//                                                                      ipv6_unicast|ipv4_multicast|ipv6_multicast|other;
//                                                                      kind: announcement|withdrawal|end_of_rib
//     ironbgpd_bgp_nlri_ignored_total{peer, reason}             — announced prefixes ignored for what they are, IPv4 and IPv6
//                                                                      together; reason: semantic (multicast or reserved, RFC
//                                                                      4271 §6.3). No series until the first
//     ironbgpd_bgp_routes_refused_total{peer, reason}           — announced routes an UPDATE's own content made unusable, IPv4
//                                                                      and IPv6 together, each once (#651); reason:
//                                                                      missing_attribute|as_zero|as_set|as_loop|
//                                                                      confed_as_path|next_hop_invalid|next_hop_own_address|
//                                                                      blackhole_denied. Import policy, RFC 4456 loops and
//                                                                      ignored prefixes are not among them. No series until
//                                                                      the first
//     ironbgpd_bgp_routes_not_sent_total{peer, afi, reason}      — routes a rule of the send path kept from the peer, per
//                                                                      applied decision (#651); reason: as_zero|as_set|
//                                                                      peers_own_address|next_hop_required|
//                                                                      originator_unknown|too_large. Export policy and split
//                                                                      horizon are not among them. No series until the first
//     ironbgpd_bgp_route_refresh_requests_total{peer, family}    — ROUTE-REFRESH requests answered (RFC 2918); requests
//                                                                      that come during a pass share the next one. family:
//                                                                      ipv4_unicast|ipv6_unicast
//     ironbgpd_bgp_end_of_rib_received_total{peer, family}       — End-of-RIBs received for a negotiated family, repeats
//                                                                      included
//     ironbgpd_bgp_otc_leak_rejected_total{peer, afi}            — routes from the peer made ineligible as RFC 9234 §5 leaks
//                                                                      (ingress 1 and 2), counted per decision (`otc_drops`)
//     ironbgpd_bgp_otc_egress_blocked_total{peer, afi, reason}   — routes RFC 9234 §5 kept from the peer, per applied export
//                                                                      decision; reason: member_as (egress from the
//                                                                      confederation with a Member-AS OTC)
//     ironbgpd_bgp_gr_stale_routes_removed_total{peer, family, reason}
//                                                                    — Graceful Restart stale routes deleted because the peer
//                                                                      did not refresh them: reason end_of_rib (RFC 4724 §4.2,
//                                                                      still stale at the family's End-of-RIB) or stale_timer
//                                                                      (RFC 8538 §4.1). family: ipv4_unicast|ipv6_unicast.
//                                                                      No series until a route is removed
//     ironbgpd_log_lines_dropped_total{reason}                   — log lines that never reached standard output (ADR-094);
//                                                                      reason: queue_full (nobody read it, or not fast
//                                                                      enough) | write_failed (closed pipe, full disk).
//                                                                      Refreshed each heartbeat, from 0
//     ironbgpd_panics_total                                      — panics in the daemon since it started, whether or not they
//                                                                      ended a task, and whether or not each was logged
//                                                                      (ADR-098). Refreshed each heartbeat, from 0
//     ironbgpd_sidecar_write_failures_total                      — RemovePeer changes (and AddPeer for a config-file address) that were not saved
//     ironbgpd_grpc_requests_too_large_total{method}             — management requests refused, before the method ran,
//                                                                      for being over the 4 MiB request limit
//                                                                      (`grpc::MAX_REQUEST_BYTES`, ADR-061); method is the
//                                                                      RPC's path, e.g. /ironbgp.v1.OriginationService/
//                                                                      OriginateRoutes. No series until one is refused
//     ironbgpd_management_requests_denied_total{reason}         — management requests refused for who sent them; reason:
//                                                                      no_certificate|unknown_client|read_only. No series
//                                                                      until the first
//     ironbgpd_management_connections_refused_total{reason}     — management connections closed before they were served
//                                                                      (ADR-096); reason: max_connections (that many are
//                                                                      open)|displaced (by a newer one, while starting)|
//                                                                      start_timeout|start_failed (TLS, or not HTTP/2)
//     ironbgpd_management_accept_errors_total                    — failed accepts on the management port: at the process's
//                                                                      descriptor limit, about ten a second
//     ironbgpd_bgp_listener_bind_failures_total{afi}             — failed attempts to bind the BGP listener again after a TCP
//                                                                      MD5 key change (#312), about ten a second while it lasts;
//                                                                      nothing listens for the family from the first until one
//                                                                      succeeds. A failure at startup is a task failure instead
//     ironbgpd_bgp_accept_errors_total{afi}                      — failed accepts on a BGP listener that is listening: at the
//                                                                      process's descriptor limit, about ten a second
//     ironbgpd_management_requests_refused_total{kind}           — management requests refused with ABORTED because as many
//                                                                      of the kind as the daemon works on at once were in
//                                                                      progress (ADR-096); kind: originate|originate_batch|
//                                                                      originate_urgent|withdraw|withdraw_batch|
//                                                                      withdraw_urgent|other_write|read|watch|watch_routes
//     ironbgpd_http_connections_refused_total{listener}          — connections over the 16 that /metrics or /livez and
//                                                                      /readyz serve at once; listener: metrics|health
//     ironbgpd_bmp_station_connections_ended_total{station, reason}
//                                                                    — connections to a BMP station that ended, or could not
//                                                                      be made (ADR-121); reason: connect_failed|
//                                                                      closed_by_station|failed|stalled (it took nothing for
//                                                                      5 minutes)|behind (over 1 MiB of Peer Up and Peer Down
//                                                                      waited for it). station: its address and port
//     ironbgpd_session_command_queue_full_total{peer}            — times the daemon found a session's command queue full
//                                                                      and left the command to wait for it (#532). More than
//                                                                      a rare one means the session is stuck. No series
//                                                                      until one is
//     ironbgpd_bgp_inbound_connections_dropped_total{peer}       — inbound connections closed because the session's command
//                                                                      queue was full (#532). No series until one is
//     ironbgpd_replay_timeouts_total                             — replay holds ended by `replay_timeout` rather than
//                                                                      `CompleteReplay`: sessions started, End-of-RIB withheld
//     ironbgp_session_event_backlog_resets_total{peer}           — sessions reset (Cease / Out of Resources) because their
//                                                                      events were not being consumed (64 held)
//     ironbgp_session_send_hold_expired_total{peer}              — sessions closed by the RFC 9687 SendHoldTimer
//     ironbgp_session_open_refused_total{peer, reason}           — peer OPENs refused with an OPEN Message Error; reason:
//                                                                      the subcode, e.g. role_mismatch (RFC 9234 §4.2)
//     ironbgp_session_connections_refused_total{peer, reason}    — connections from a configured peer that did not become the
//                                                                      session's (#651); reason: tcp_md5|ttl|
//                                                                      already_established|open|open_timeout|
//                                                                      peer_notification|collision. No series until one is
//     ironbgp_session_unauthenticated_connections_total{peer}    — inbound connections accepted without the TCP MD5
//                                                                      configured for the peer (best-effort enforcement)
//     ironbgp_session_malformed_attributes_total{peer, type_code, action}
//                                                                    — malformed path attributes in received UPDATEs, one
//                                                                      for each error the decoder found (RFC 7606, ADR-097);
//                                                                      type_code: the number, or other if the decoder does
//                                                                      not know it; action: session_reset|treat_as_withdraw|
//                                                                      attribute_discard. No series until one is found
//     ironbgp_session_close_drain_expired_total{peer}            — retired sessions whose peer had not ended the connection
//                                                                      by the close deadline (ADR-058)
//     ironbgp_session_automatic_restarts_stopped_total{peer}     — sessions left down by the RFC 4486 §4 bound on automatic
//                                                                      restarts (ADR-023)
//     ironbgp_session_gr_collision_override_total{peer}          — Established sessions replaced by a new connection from
//                                                                      the same peer, under RFC 4724 §5's Graceful Restart
//                                                                      override (#531). No series until one is
//
// Cardinality note: a peer's series exist while it is configured. RemovePeer
// removes every series with its `peer` label, those of ironbgp-session too, and
// none is created for an address that is no configured peer (#243,
// `metrics/peer_series.rs`). The label is the address without a port.
//
// Registration note: every gauge/counter above is created lazily — the first
// time a peer's label value is used. A peer that is *configured* but never
// reaches Established therefore has no series at all (not even
// `session_up=0`), which is indistinguishable from an unconfigured peer on a
// dashboard. `register_peer` (below) pre-creates the peer-state gauges at
// zero so a configured-but-never-established peer is still visible.

mod peer_series;

use std::future::Future;
use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ironbgp_session::transport::TerminationReason;
use metrics_exporter_prometheus::{BuildError, Matcher, PrometheusBuilder, PrometheusRecorder};

use self::peer_series::PeerSeries;
use crate::metrics_endpoint::MetricsEndpoint;
use crate::supervision::{
    Task,
    health::{Condition, ListenerFamily, Reason, Report},
    http,
};

/// Bucket upper bounds (seconds) for every `*_seconds` histogram.
const LATENCY_BUCKETS: &[f64] = &[
    0.0001, 0.0005, 0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

/// Bucket upper bounds (seconds) for the state lock's hold and wait times:
/// finer than [`LATENCY_BUCKETS`] around the few milliseconds a pump may hold
/// it (#281, `outbound_queue::HOLD_TIME`), so a bound can be read off them.
const LOCK_BUCKETS: &[f64] = &[
    0.000_05, 0.0001, 0.000_25, 0.0005, 0.001, 0.002, 0.003, 0.004, 0.005, 0.0075, 0.01, 0.015,
    0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

/// Bucket upper bounds (seconds) for the time to send an initial table: from
/// an empty table to millions of routes to a slow peer.
const EXPORT_BUCKETS: &[f64] = &[
    0.01, 0.1, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0, 3600.0,
];

/// Bucket upper bounds (seconds) for MRAI holds: up to the longest
/// `advertisement_interval` (600 s), finer around RFC 4271's suggested 5 s and
/// 30 s, so a hold that outlasts its interval shows.
const MRAI_BUCKETS: &[f64] = &[
    0.1, 0.5, 1.0, 2.0, 5.0, 6.0, 10.0, 15.0, 20.0, 25.0, 30.0, 31.0, 35.0, 45.0, 60.0, 120.0,
    300.0, 600.0, 601.0,
];

/// Bucket upper bounds for the event-loop batch-size histogram (events
/// coalesced under one write-lock hold). The channel into the loop holds 256.
const BATCH_BUCKETS: &[f64] = &[
    1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0, 1024.0,
];

/// Time allowed for a whole scrape: Prometheus's own default `scrape_timeout`.
const SCRAPE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often what the histograms have collected is drained, so that it does
/// not grow while nobody scrapes: the exporter's own default.
const UPKEEP_INTERVAL: Duration = Duration::from_secs(5);

/// Install the Prometheus recorder and bind the HTTP scrape listener, which
/// serves once the returned future is polled. The caller spawns it and watches
/// it; it never ends.
///
/// The listener is [`http::serve_get`], not the exporter's own, which serves
/// any number of connections for any length of time, and at the process's
/// descriptor limit retries `accept` in a loop that logs each failure (#624).
///
/// Must be called from within a Tokio runtime. A failure here degrades the
/// daemon rather than crashing it: BGP session management and route
/// propagation do not depend on metrics being available.
///
/// # Errors
///
/// Returns an error if the recorder has already been installed (only one
/// recorder may be installed per process) or if binding to the endpoint's
/// address fails (e.g. already in use, or insufficient privilege for a low
/// port number).
pub(crate) fn install(
    endpoint: MetricsEndpoint,
) -> Result<impl Future<Output = ()> + Send + 'static, String> {
    let listener = std::net::TcpListener::bind(endpoint.bind())
        .and_then(|listener| {
            listener.set_nonblocking(true)?;
            tokio::net::TcpListener::from_std(listener)
        })
        .map_err(|e| format!("failed to create HTTP listener: {e}"))?;
    let series = PeerSeries::new(recorder).map_err(|e| e.to_string())?;
    peer_series::install(&series)?;
    endpoint.announce();
    Ok(export(listener, series))
}

async fn export(listener: tokio::net::TcpListener, series: PeerSeries) {
    let upkeep = series.clone();
    let upkeep = async move {
        loop {
            tokio::time::sleep(UPKEEP_INTERVAL).await;
            upkeep.run_upkeep();
        }
    };
    // As the exporter's own listener answers: any path but this one is a
    // scrape.
    let scrapes = http::serve_get(listener, "metrics", SCRAPE_TIMEOUT, move |path| {
        http::Response {
            status: "200 OK",
            content_type: "text/plain",
            body: if path == "/health" {
                "OK".to_owned()
            } else {
                series.render()
            },
        }
    });
    tokio::join!(upkeep, scrapes);
}

fn recorder() -> Result<PrometheusRecorder, BuildError> {
    Ok(PrometheusBuilder::new()
        // Without explicit buckets the exporter renders histograms as
        // summaries (client-side quantiles), which cannot be aggregated across
        // peers or scrapes. The PR-1 latency histograms need real buckets so
        // `histogram_quantile()` works; the range spans 100 µs (an idle lock
        // hold) to 30 s (far past any BGP hold time).
        .set_buckets_for_metric(Matcher::Suffix("_seconds".to_string()), LATENCY_BUCKETS)?
        .set_buckets_for_metric(
            Matcher::Full("ironbgpd_event_loop_batch_events".to_string()),
            BATCH_BUCKETS,
        )?
        // A full match wins over the `_seconds` suffix above.
        .set_buckets_for_metric(
            Matcher::Full("ironbgpd_bgp_initial_export_seconds".to_string()),
            EXPORT_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("ironbgpd_bgp_mrai_hold_seconds".to_string()),
            MRAI_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("ironbgpd_state_lock_hold_seconds".to_string()),
            LOCK_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("ironbgpd_state_lock_wait_seconds".to_string()),
            LOCK_BUCKETS,
        )?
        .build_recorder())
}

/// Creates the task-failure counters at zero, so an alert on an increase sees
/// the first failure.
pub fn init_task_failures() {
    for task in Task::ALL {
        metrics::counter!("ironbgpd_task_failures_total", "task" => task.label()).increment(0);
    }
    metrics::counter!("ironbgpd_task_restarts_total", "task" => Task::PeerSession.label())
        .increment(0);
}

const BGP_LISTENER_BIND_FAILURES: &str = "ironbgpd_bgp_listener_bind_failures_total";
const BGP_ACCEPT_ERRORS: &str = "ironbgpd_bgp_accept_errors_total";

/// Creates the BGP listeners' failure counters at zero, for the same reason.
pub fn init_listener_failures() {
    for family in [ListenerFamily::Ipv4, ListenerFamily::Ipv6] {
        metrics::counter!(BGP_LISTENER_BIND_FAILURES, "afi" => family.afi()).increment(0);
        metrics::counter!(BGP_ACCEPT_ERRORS, "afi" => family.afi()).increment(0);
    }
}

/// Counts a failed attempt to bind a BGP listener again.
pub(crate) fn on_listener_bind_failure(family: ListenerFamily) {
    metrics::counter!(BGP_LISTENER_BIND_FAILURES, "afi" => family.afi()).increment(1);
}

/// Counts a failed accept on a BGP listener that is listening.
pub(crate) fn on_bgp_accept_error(family: ListenerFamily) {
    metrics::counter!(BGP_ACCEPT_ERRORS, "afi" => family.afi()).increment(1);
}

/// Counts a command that found `peer`'s session's queue full and waits.
pub(crate) fn on_session_command_queue_full(peer: IpAddr) {
    metrics::counter!("ironbgpd_session_command_queue_full_total", "peer" => peer.to_string())
        .increment(1);
}

/// Counts an inbound connection closed because its session's queue was full.
pub(crate) fn on_inbound_connection_dropped(peer: IpAddr) {
    metrics::counter!("ironbgpd_bgp_inbound_connections_dropped_total", "peer" => peer.to_string())
        .increment(1);
}

const BMP_CONNECTED: &str = "ironbgpd_bmp_station_connected";
const BMP_DUMPED: &str = "ironbgpd_bmp_station_dump_complete";
const BMP_PENDING: &str = "ironbgpd_bmp_station_pending_prefixes";
const BMP_ENDED: &str = "ironbgpd_bmp_station_connections_ended_total";

/// Creates a BMP station's series: not connected, nothing owed, and nothing
/// ended for any of `reasons` yet. `station` is its address and port.
pub(crate) fn init_bmp_station(station: &str, reasons: &[&'static str]) {
    set_bmp_station_connected(station, false);
    set_bmp_station_dumped(station, false);
    bmp_station_pending(station).set(0.0);
    for &reason in reasons {
        metrics::counter!(BMP_ENDED, "station" => station.to_owned(), "reason" => reason)
            .increment(0);
    }
}

pub(crate) fn set_bmp_station_connected(station: &str, connected: bool) {
    metrics::gauge!(BMP_CONNECTED, "station" => station.to_owned()).set(if connected {
        1.0
    } else {
        0.0
    });
}

/// Whether the station has been sent all there was when it connected.
pub(crate) fn set_bmp_station_dumped(station: &str, dumped: bool) {
    metrics::gauge!(BMP_DUMPED, "station" => station.to_owned()).set(f64::from(u8::from(dumped)));
}

/// The gauge of the prefixes changed and not yet sent to a station. The caller
/// keeps it: looking it up for each change would cost more than the change.
pub(crate) fn bmp_station_pending(station: &str) -> metrics::Gauge {
    metrics::gauge!(BMP_PENDING, "station" => station.to_owned())
}

/// Counts a connection to a BMP station that ended, or could not be made.
pub(crate) fn on_bmp_station_ended(station: &str, reason: &'static str) {
    metrics::counter!(BMP_ENDED, "station" => station.to_owned(), "reason" => reason).increment(1);
}

/// Counts the loss of a long-lived task.
pub fn on_task_failure(task: Task) {
    metrics::counter!("ironbgpd_task_failures_total", "task" => task.label()).increment(1);
}

/// Counts the replacement of a lost task.
pub fn on_task_restart(task: Task) {
    metrics::counter!("ironbgpd_task_restarts_total", "task" => task.label()).increment(1);
}

/// Sets the health gauges from `report`.
pub fn publish_health(report: &Report) {
    metrics::gauge!("ironbgpd_health_ready").set(f64::from(u8::from(report.ready)));
    for condition in Condition::ALL {
        let reason = condition.code();
        let holds =
            |reasons: &[Reason]| f64::from(u8::from(reasons.iter().any(|r| r.reason == reason)));
        metrics::gauge!("ironbgpd_health_degraded", "reason" => reason)
            .set(holds(&report.degraded));
        metrics::gauge!("ironbgpd_health_unmet_requirement", "reason" => reason)
            .set(holds(&report.not_ready));
    }
}

/// Accepts metrics of `peer`, which are dropped for an address that is no
/// configured peer, and pre-creates the peer-state gauges at zero so a configured peer that never
/// reaches Established is still visible on a dashboard (as "down"), rather
/// than having no series at all until its first Established/Terminated
/// event. Call once per peer, after `install` — at daemon startup for every
/// statically-configured peer, and from the dynamic-peer `AddPeer` handler,
/// before that peer's session task is spawned (so there is no session yet
/// that could have already set `session_up` to a nonzero value).
pub fn register_peer(peer: IpAddr) {
    peer_series::add_peer(peer);
    let p = peer.to_string();
    metrics::gauge!("ironbgpd_bgp_session_up", "peer" => p.clone()).set(0.0_f64);
    metrics::gauge!("ironbgpd_bgp_adj_rib_in_prefixes", "peer" => p.clone()).set(0.0_f64);
    metrics::gauge!("ironbgpd_bgp_adj_rib_out_prefixes", "peer" => p).set(0.0_f64);
    set_session_without_capabilities(peer, false);
    for condition in crate::daemon::peer_conditions::PeerCondition::ALL {
        set_peer_condition(peer, condition.code(), false);
    }
}

/// Whether `condition` holds for `peer` (ADR-124).
pub fn set_peer_condition(peer: IpAddr, condition: &'static str, holds: bool) {
    metrics::gauge!(
        "ironbgpd_peer_condition",
        "peer" => peer.to_string(),
        "condition" => condition
    )
    .set(if holds { 1.0_f64 } else { 0.0 });
}

/// Removes every series of `peer`, in whichever crate it is recorded. What is
/// still recorded for the peer afterwards goes nowhere ([`peer_series`]).
pub fn remove_peer(peer: IpAddr) {
    peer_series::remove_peer(peer);
}

/// Whether BGP sessions are being held until the controller has replayed
/// (`[daemon] replay_timeout`). No series when that is off.
pub fn set_sessions_held(held: bool) {
    metrics::gauge!("ironbgpd_sessions_held").set(if held { 1.0_f64 } else { 0.0 });
}

/// Whether this start could tell a restart from a first start, from its
/// restart marker (#531). Set once, before any session: `available` is 1 and
/// `unavailable` 0, or the other way round. Unavailable, the Restart State
/// bit is clear as a fallback.
pub fn set_restart_detection(available: bool) {
    let [on, off] = if available {
        [1.0_f64, 0.0]
    } else {
        [0.0, 1.0]
    };
    metrics::gauge!("ironbgpd_gr_restart_detection", "state" => "available").set(on);
    metrics::gauge!("ironbgpd_gr_restart_detection", "state" => "unavailable").set(off);
}

/// Whether the daemon is waiting for `CompleteReplay`, and for how long
/// (`None` once it came). While it waits, End-of-RIB is withheld (ADR-062).
pub fn set_replay_incomplete(waited: Option<std::time::Duration>) {
    metrics::gauge!("ironbgpd_replay_incomplete").set(if waited.is_some() { 1.0_f64 } else { 0.0 });
    metrics::gauge!("ironbgpd_replay_incomplete_seconds")
        .set(waited.map_or(0.0, |d| d.as_secs_f64()));
}

/// The most records one answer from the RTR cache has staged, and the bound
/// on one (ADR-077). Published by the heartbeat from the client's status.
#[allow(clippy::cast_precision_loss)]
pub fn set_rpki_answer_records(largest: usize, limit: usize) {
    metrics::gauge!("ironbgpd_rpki_answer_records").set(largest as f64);
    metrics::gauge!("ironbgpd_rpki_answer_records_limit").set(limit as f64);
}

/// Publishes the replay-timeout counter before it has anything to count.
pub fn register_replay_timeouts() {
    metrics::counter!("ironbgpd_replay_timeouts_total").increment(0);
}

/// Held sessions were started because no `CompleteReplay` came in time. Their
/// End-of-RIB still waits for it.
pub fn on_replay_timeout() {
    metrics::counter!("ironbgpd_replay_timeouts_total").increment(1);
}

/// A management request was refused before its method ran, for being larger
/// than the daemon takes. `method` is the RPC's path.
pub fn on_grpc_request_too_large(method: &str) {
    metrics::counter!("ironbgpd_grpc_requests_too_large_total", "method" => method.to_owned())
        .increment(1);
}

/// How much of the log waits to be written, and what has been lost of it
/// since the start (ADR-094).
#[allow(clippy::cast_precision_loss)]
pub fn set_log_queue(usage: crate::log_queue::Usage) {
    metrics::gauge!("ironbgpd_log_queue_bytes").set(usage.waiting as f64);
    for (reason, lines) in [
        ("queue_full", usage.lost.queue_full),
        ("write_failed", usage.lost.write_failed),
    ] {
        metrics::counter!("ironbgpd_log_lines_dropped_total", "reason" => reason).absolute(lines);
    }
}

/// Publishes when the daemon started, so that a restart shows in the metrics
/// however quiet the daemon is: no counter is sure to have moved before it.
pub fn set_start_time(at: SystemTime) {
    let since_epoch = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    metrics::gauge!("ironbgpd_start_time_seconds").set(since_epoch.as_secs_f64());
}

/// Publishes how much memory the daemon has allocated and not freed.
#[allow(clippy::cast_precision_loss)]
pub fn set_memory_allocated(bytes: usize) {
    metrics::gauge!("ironbgpd_memory_allocated_bytes").set(bytes as f64);
}

/// Publishes how much physical memory the process holds.
#[allow(clippy::cast_precision_loss)]
pub fn set_memory_resident(bytes: usize) {
    metrics::gauge!("ironbgpd_memory_resident_bytes").set(bytes as f64);
}

/// Panics since the daemon started (ADR-098).
pub fn set_panics(count: u64) {
    metrics::counter!("ironbgpd_panics_total").absolute(count);
}

/// A dynamic-peer change is in effect but could not be saved.
pub fn on_sidecar_write_failure() {
    metrics::counter!("ironbgpd_sidecar_write_failures_total").increment(1);
}

pub fn on_update_sent(peer: IpAddr) {
    metrics::counter!("ironbgpd_bgp_updates_sent_total", "peer" => peer.to_string()).increment(1);
}

/// A `WatchRoutes` subscriber's pending prefixes went from `before` to
/// `after` (ADR-083).
#[allow(clippy::cast_precision_loss)]
pub fn add_watch_routes_pending(before: usize, after: usize) {
    if before == after {
        return;
    }
    let gauge = metrics::gauge!("ironbgpd_watch_routes_pending_prefixes");
    if after > before {
        gauge.increment((after - before) as f64);
    } else {
        gauge.decrement((before - after) as f64);
    }
}

/// [`OutboundGauges::set_pending`] by name, as before #509: for the negative
/// control of the gauges' counted-cost test (`Mutant::OutboundGaugesByName`).
#[cfg(test)]
#[allow(clippy::cast_precision_loss)]
pub fn set_outbound_pending(peer: IpAddr, afi: &'static str, pending: usize, oldest_seconds: f64) {
    let p = peer.to_string();
    metrics::gauge!("ironbgpd_bgp_outbound_pending_prefixes", "peer" => p.clone(), "afi" => afi)
        .set(pending as f64);
    metrics::gauge!("ironbgpd_bgp_outbound_oldest_pending_seconds", "peer" => p, "afi" => afi)
        .set(oldest_seconds);
}

/// [`OutboundGauges::set_walk`] by name, as [`set_outbound_pending`].
#[cfg(test)]
#[allow(clippy::cast_precision_loss)]
pub fn set_outbound_walk(peer: IpAddr, afi: &'static str, walked: usize, remaining: usize) {
    let p = peer.to_string();
    metrics::gauge!("ironbgpd_bgp_outbound_walk_prefixes_walked", "peer" => p.clone(), "afi" => afi)
        .set(walked as f64);
    metrics::gauge!("ironbgpd_bgp_outbound_walk_prefixes_remaining", "peer" => p, "afi" => afi)
        .set(remaining as f64);
}

/// One session's outbound gauges, as handles made when the session starts.
///
/// The pump publishes them after every turn it gives the session, many times
/// a second during a load. By name, each publish formatted the peer's address
/// and looked up eight series in the recorder's registry: about 4 % of the
/// daemon's instructions for a 1M-route origination to one peer (#509).
/// Through a handle, a set is one atomic store.
pub struct OutboundGauges {
    /// Per family, IPv4 then IPv6.
    pending: [metrics::Gauge; 2],
    oldest: [metrics::Gauge; 2],
    walked: [metrics::Gauge; 2],
    remaining: [metrics::Gauge; 2],
}

impl std::fmt::Debug for OutboundGauges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboundGauges").finish_non_exhaustive()
    }
}

impl OutboundGauges {
    /// The handles of `peer`'s outbound series, which the recorder installed
    /// now keeps.
    pub fn new(peer: IpAddr) -> Self {
        let p = peer.to_string();
        let each = |name: &'static str| {
            ["ipv4", "ipv6"].map(|afi| metrics::gauge!(name, "peer" => p.clone(), "afi" => afi))
        };
        Self {
            pending: each("ironbgpd_bgp_outbound_pending_prefixes"),
            oldest: each("ironbgpd_bgp_outbound_oldest_pending_seconds"),
            walked: each("ironbgpd_bgp_outbound_walk_prefixes_walked"),
            remaining: each("ironbgpd_bgp_outbound_walk_prefixes_remaining"),
        }
    }

    /// What the session is still owed in IPv4 (IPv6 if `v6`): `pending`
    /// prefixes, the oldest of them marked `oldest_seconds` ago.
    #[allow(clippy::cast_precision_loss)]
    pub fn set_pending(&self, v6: bool, pending: usize, oldest_seconds: f64) {
        let i = usize::from(v6);
        self.pending[i].set(pending as f64);
        self.oldest[i].set(oldest_seconds);
    }

    /// Where the session's pass over the IPv4 (IPv6 if `v6`) table is
    /// (#281): `walked` prefixes visited, about `remaining` left (the table's
    /// size now, less what was visited). Both 0 while no pass is under way.
    #[allow(clippy::cast_precision_loss)]
    pub fn set_walk(&self, v6: bool, walked: usize, remaining: usize) {
        let i = usize::from(v6);
        self.walked[i].set(walked as f64);
        self.remaining[i].set(remaining as f64);
    }

    /// The session owes nothing: it has ended, or has just begun.
    pub fn clear(&self) {
        for v6 in [false, true] {
            self.set_pending(v6, 0, 0.0);
            self.set_walk(v6, 0, 0);
        }
    }
}

/// Work for `peer` was left waiting for room in its session's UPDATE queue.
pub fn on_outbound_queue_full(peer: IpAddr) {
    metrics::counter!("ironbgpd_bgp_outbound_queue_full_total", "peer" => peer.to_string())
        .increment(1);
}

/// A withdrawal of a route `peer` may hold stale was left to End-of-RIB: its
/// session's family owed as many as it may (#703, `STALE_WITHDRAWALS_MOST`).
/// Each prefix once per window, for the first `DEFERRED_SEEN_MOST` (4,096)
/// prefixes; past that, each request.
pub fn on_stale_withdrawal_deferred(peer: IpAddr, v6: bool) {
    metrics::counter!(
        "ironbgpd_bgp_stale_withdrawals_deferred_total",
        "peer" => peer.to_string(),
        "afi" => if v6 { "ipv6" } else { "ipv4" }
    )
    .increment(1);
}

/// Bulk for `peer` was held back `ms` milliseconds more by its
/// `send_rate_limit` (ADR-123).
pub fn on_send_rate_limited(peer: IpAddr, ms: u64) {
    metrics::counter!(
        "ironbgpd_bgp_send_rate_limited_milliseconds_total",
        "peer" => peer.to_string()
    )
    .increment(ms);
}

/// MRAI held back the announcement of `held` more destinations to `peer`.
pub fn on_mrai_held(peer: IpAddr, held: u64) {
    if held > 0 {
        metrics::counter!("ironbgpd_bgp_mrai_held_total", "peer" => peer.to_string())
            .increment(held);
    }
}

/// Destinations MRAI held back for `peer` were released after `held_for`.
pub fn on_mrai_released(peer: IpAddr, held_for: &[std::time::Duration]) {
    if held_for.is_empty() {
        return;
    }
    let histogram =
        metrics::histogram!("ironbgpd_bgp_mrai_hold_seconds", "peer" => peer.to_string());
    for d in held_for {
        histogram.record(d.as_secs_f64());
    }
}

/// `peer`'s session was sent End-of-RIB for `afi`, `elapsed` after it was
/// Established.
pub fn on_initial_export_complete(peer: IpAddr, afi: &'static str, elapsed: std::time::Duration) {
    metrics::histogram!(
        "ironbgpd_bgp_initial_export_seconds",
        "peer" => peer.to_string(),
        "afi" => afi
    )
    .record(elapsed.as_secs_f64());
}

pub fn on_session_established(peer: IpAddr) {
    let p = peer.to_string();
    metrics::counter!("ironbgpd_bgp_sessions_established_total", "peer" => p.clone()).increment(1);
    metrics::gauge!("ironbgpd_bgp_session_up", "peer" => p.clone()).set(1.0_f64);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    metrics::gauge!(
        "ironbgpd_bgp_session_established_timestamp_seconds",
        "peer" => p
    )
    .set(ts);
}

/// Whether `peer`'s established session began with an OPEN of ours without the
/// Capabilities parameter (RFC 5492 §3, ADR-107).
pub fn set_session_without_capabilities(peer: IpAddr, without: bool) {
    metrics::gauge!("ironbgpd_bgp_session_without_capabilities", "peer" => peer.to_string())
        .set(if without { 1.0_f64 } else { 0.0 });
}

/// Whether `peer`'s established session negotiated IPv6 unicast without an
/// IPv6 next hop of ours to send it (ADR-076).
pub fn set_ipv6_next_hop_missing(peer: IpAddr, missing: bool) {
    metrics::gauge!("ironbgpd_bgp_ipv6_next_hop_missing", "peer" => peer.to_string())
        .set(if missing { 1.0_f64 } else { 0.0 });
}

/// Whether `peer`'s established session negotiated IPv4 unicast without an
/// IPv4 next hop of ours to send it: no IPv4 local address (ADR-076, #686).
pub fn set_ipv4_next_hop_missing(peer: IpAddr, missing: bool) {
    metrics::gauge!("ironbgpd_bgp_ipv4_next_hop_missing", "peer" => peer.to_string())
        .set(if missing { 1.0_f64 } else { 0.0 });
}

/// The `reason` label of `ironbgpd_bgp_sessions_terminated_total`, which
/// logs that report a session's end also use.
#[must_use]
pub fn termination_reason_label(reason: &TerminationReason) -> &'static str {
    match reason {
        TerminationReason::Unclean => "unclean",
        TerminationReason::Notification(_) => "notification",
        TerminationReason::NotificationSent(_) => "notification_sent",
        TerminationReason::OperatorStop(_) => "operator_stop",
        // RFC 9687 §7: report the reason in operational state.
        TerminationReason::SendHoldTimerExpired => "send_hold_timer_expired",
    }
}

pub fn on_session_terminated(peer: IpAddr, reason: &TerminationReason) {
    let p = peer.to_string();
    let reason_label = termination_reason_label(reason);
    metrics::counter!(
        "ironbgpd_bgp_sessions_terminated_total",
        "peer" => p.clone(),
        "reason" => reason_label
    )
    .increment(1);
    metrics::gauge!("ironbgpd_bgp_session_up", "peer" => p.clone()).set(0.0_f64);
    // Zero out per-peer RIB gauges so they don't show stale values.
    metrics::gauge!("ironbgpd_bgp_adj_rib_in_prefixes", "peer" => p.clone()).set(0.0_f64);
    metrics::gauge!("ironbgpd_bgp_adj_rib_out_prefixes", "peer" => p).set(0.0_f64);
    set_session_without_capabilities(peer, false);
    set_ipv6_next_hop_missing(peer, false);
    set_ipv4_next_hop_missing(peer, false);
}

pub fn on_route_update(peer: IpAddr) {
    metrics::counter!("ironbgpd_bgp_updates_received_total", "peer" => peer.to_string())
        .increment(1);
}

// Route/prefix counts are RIB sizes (well under 2^52), so the usize -> f64
// casts below never lose precision; Prometheus gauges are f64 by wire format.
//
// The RIB size gauges are set where the state they report changes, not by the
// code paths that happen to change it: those include the event loop, its
// timers, the outbound pump and every management call, and a path that forgot
// to refresh a gauge left it stale (#459).

/// A configured peer's Adj-RIB-In and Adj-RIB-Out gauges, kept by
/// `DaemonState` from the peer's first count until it is removed (#522).
///
/// `sync_received` and `sync_advertised` set these on every change, for every
/// peer a propagation pass looks at (#459). Looking a gauge up by name for
/// each set formats the peer's address and searches the registry: about 3 %
/// of the daemon's CPU taking in eight full tables. A handle's set is one
/// atomic store.
///
/// A handle writes to the recorder installed when it was made, so one is made
/// at the peer's first count, which comes after the recorder is installed at
/// startup, and dropped when the peer is removed: a peer added again gets new
/// ones.
pub struct PeerRibGauges {
    adj_rib_in: metrics::Gauge,
    adj_rib_out: metrics::Gauge,
}

impl PeerRibGauges {
    pub fn new(peer: IpAddr) -> Self {
        let p = peer.to_string();
        Self {
            adj_rib_in: metrics::gauge!("ironbgpd_bgp_adj_rib_in_prefixes", "peer" => p.clone()),
            adj_rib_out: metrics::gauge!("ironbgpd_bgp_adj_rib_out_prefixes", "peer" => p),
        }
    }

    /// As [`set_adj_rib_in`].
    #[allow(clippy::cast_precision_loss)]
    pub fn set_adj_rib_in(&self, prefixes: usize) {
        self.adj_rib_in.set(prefixes as f64);
    }

    /// As [`set_adj_rib_out`].
    #[allow(clippy::cast_precision_loss)]
    pub fn set_adj_rib_out(&self, prefixes: usize) {
        self.adj_rib_out.set(prefixes as f64);
    }
}

/// Sets `peer`'s Adj-RIB-In gauge. Called only from
/// `DaemonState::sync_received`, the one place the per-peer count the
/// management API reports is derived, so the two cannot disagree: through the
/// peer's [`PeerRibGauges`], or here for an address that is not a configured
/// peer.
#[allow(clippy::cast_precision_loss)]
pub fn set_adj_rib_in(peer: IpAddr, prefixes: usize) {
    metrics::gauge!("ironbgpd_bgp_adj_rib_in_prefixes", "peer" => peer.to_string())
        .set(prefixes as f64);
}

/// Sets `peer`'s Adj-RIB-Out gauge. Called only from
/// `DaemonState::sync_advertised`, as [`set_adj_rib_in`].
#[allow(clippy::cast_precision_loss)]
pub fn set_adj_rib_out(peer: IpAddr, prefixes: usize) {
    metrics::gauge!("ironbgpd_bgp_adj_rib_out_prefixes", "peer" => peer.to_string())
        .set(prefixes as f64);
}

/// Sets the Loc-RIB size gauges. Called from `DaemonState::flush_pending`,
/// which every write that can change the Loc-RIB ends with, and once at
/// startup.
#[allow(clippy::cast_precision_loss)]
pub fn set_loc_rib_sizes(loc_rib_v4: usize, loc_rib_v6: usize) {
    metrics::gauge!("ironbgpd_bgp_loc_rib_prefixes", "afi" => "ipv4").set(loc_rib_v4 as f64);
    metrics::gauge!("ironbgpd_bgp_loc_rib_prefixes", "afi" => "ipv6").set(loc_rib_v6 as f64);
}

/// Update the self-originated route count after an origination or withdrawal
/// batch. Call with the current `.len()` of `rib.originated_routes` /
/// `rib.originated_routes_v6` — always an absolute `set()`, not a delta, since
/// the exact count is already known at every call site in
/// `daemon/origination.rs`. Also pre-set to `(0, 0)` at daemon startup
/// (alongside `set_loc_rib_sizes(0, 0)`) so a daemon that has
/// originated nothing shows a real `0`, not a missing series.
#[allow(clippy::cast_precision_loss)]
pub fn update_originated_routes(originated_v4: usize, originated_v6: usize) {
    metrics::gauge!("ironbgpd_bgp_originated_routes", "afi" => "ipv4").set(originated_v4 as f64);
    metrics::gauge!("ironbgpd_bgp_originated_routes", "afi" => "ipv6").set(originated_v6 as f64);
}

/// Publishes how many distinct rare-attribute sets the received and the
/// originated interners hold (ADR-025, ADR-104). Called each heartbeat.
#[allow(clippy::cast_precision_loss)]
pub fn set_shared_attribute_sets(received: usize, originated: usize) {
    metrics::gauge!("ironbgpd_rib_shared_attribute_sets", "kind" => "received")
        .set(received as f64);
    metrics::gauge!("ironbgpd_rib_shared_attribute_sets", "kind" => "originated")
        .set(originated as f64);
}

/// Publishes how many routes the Adj-RIBs-In and the Loc-RIBs store, both
/// families, and how many distinct attribute records they share (ADR-113).
/// Called each heartbeat.
#[allow(clippy::cast_precision_loss)]
pub fn set_stored_routes(adj_rib_in: usize, loc_rib: usize, records: usize) {
    metrics::gauge!("ironbgpd_rib_stored_routes", "table" => "adj_rib_in").set(adj_rib_in as f64);
    metrics::gauge!("ironbgpd_rib_stored_routes", "table" => "loc_rib").set(loc_rib as f64);
    metrics::gauge!("ironbgpd_rib_attribute_records").set(records as f64);
}

/// Publishes each Loc-RIB's peer slots (ADR-105): `(in use, allocated)`
/// for IPv4 and IPv6. Called each heartbeat.
#[allow(clippy::cast_precision_loss)]
pub fn set_peer_slots(v4: (usize, usize), v6: (usize, usize)) {
    for (afi, (in_use, allocated)) in [("ipv4", v4), ("ipv6", v6)] {
        metrics::gauge!("ironbgpd_rib_peer_slots", "afi" => afi, "state" => "in_use")
            .set(in_use as f64);
        metrics::gauge!("ironbgpd_rib_peer_slots", "afi" => afi, "state" => "allocated")
            .set(allocated as f64);
    }
}

/// Publishes the limits on originated routes (ADR-093), a gauge for each
/// family that has one, and the refusal counters at 0. Called once at
/// startup.
#[allow(clippy::cast_precision_loss)]
pub fn init_originated_limit(v4: Option<usize>, v6: Option<usize>) {
    for (afi, limit) in [("ipv4", v4), ("ipv6", v6)] {
        if let Some(limit) = limit {
            metrics::gauge!("ironbgpd_originated_route_limit", "afi" => afi).set(limit as f64);
        }
        metrics::counter!("ironbgpd_originated_routes_refused_total", "afi" => afi).increment(0);
    }
}

/// `routes` new routes of `afi` were refused because their call would have
/// passed the family's limit.
pub fn on_originated_routes_refused(afi: &'static str, routes: usize) {
    metrics::counter!("ironbgpd_originated_routes_refused_total", "afi" => afi)
        .increment(routes as u64);
}

/// Kernel FIB write operation, the `op` of
/// `ironbgpd_bgp_fib_write_failures_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FibOp {
    Install,
    Blackhole,
    Withdraw,
    WithdrawBlackhole,
}

impl FibOp {
    fn label(self) -> &'static str {
        match self {
            FibOp::Install => "install",
            FibOp::Blackhole => "blackhole",
            FibOp::Withdraw => "withdraw",
            FibOp::WithdrawBlackhole => "withdraw_blackhole",
        }
    }
}

/// Pre-set `ironbgpd_bgp_fib_routes_installed{afi}` to `0` at daemon
/// startup, matching `set_loc_rib_sizes`/`update_originated_routes`'s "always a
/// real zero, never a missing series" convention — otherwise the gauge stays
/// entirely absent until the first kernel write, which is
/// indistinguishable on a dashboard from "never checked."
///
/// This reflects only *this process's* FIB bookkeeping since startup; it does
/// not reconcile against any kernel FIB state a prior ironbgpd process may
/// have left behind (#240).
pub fn init_fib_routes_installed() {
    set_fib_routes_installed(0, 0);
    set_fib_journal_failing(false);
    for afi in ["ipv4", "ipv6"] {
        metrics::counter!(FIB_DISPLACEMENTS, "afi" => afi).absolute(0);
    }
}

/// Creates the gauges of selected routes the kernel does not hold at zero.
/// Not where the route writer could not be opened: it is what counts them, so
/// they would stay at zero with nothing installed.
pub fn init_fib_routes_not_installed() {
    for afi in ["ipv4", "ipv6"] {
        set_fib_routes_uninstalled(afi, 0);
        set_fib_routes_blocked(afi, 0);
    }
}

const FIB_DISPLACEMENTS: &str = "ironbgpd_bgp_fib_displacement_removals_requested_total";

/// Count one learned route the daemon asked the kernel to remove because an
/// originated route, which is not installed, was selected over it (ADR-109).
/// The request, not its outcome: a removal the kernel refuses is a write
/// failure, counted by [`on_fib_write_failed`].
pub fn on_fib_displacement_requested(afi: &'static str) {
    metrics::counter!(FIB_DISPLACEMENTS, "afi" => afi).increment(1);
}

/// Set `ironbgpd_bgp_fib_routes_installed{afi}`: the routes the kernel writer
/// holds, null routes included.
///
/// This tracks actual kernel FIB state, as opposed to `loc_rib_prefixes`, which
/// tracks intended state; persistent divergence between the two is itself a
/// meaningful signal (the kernel is not converging with Loc-RIB).
#[allow(clippy::cast_precision_loss)]
pub fn set_fib_routes_installed(v4: usize, v6: usize) {
    metrics::gauge!("ironbgpd_bgp_fib_routes_installed", "afi" => "ipv4").set(v4 as f64);
    metrics::gauge!("ironbgpd_bgp_fib_routes_installed", "afi" => "ipv6").set(v6 as f64);
}

/// Set `ironbgpd_bgp_fib_journal_failing`: 1 while kernel routes are not
/// being changed because the change cannot be recorded.
pub fn set_fib_journal_failing(failing: bool) {
    metrics::gauge!("ironbgpd_bgp_fib_journal_failing").set(f64::from(u8::from(failing)));
}

/// Set `ironbgpd_bgp_fib_routes_blocked{afi}`: routes not installed because
/// another route holds their prefix at `fib_metric`.
#[allow(clippy::cast_precision_loss)]
pub fn set_fib_routes_blocked(afi: &'static str, count: usize) {
    metrics::gauge!("ironbgpd_bgp_fib_routes_blocked", "afi" => afi).set(count as f64);
}

/// Set `ironbgpd_bgp_fib_routes_uninstalled{afi}`: unicast routes the
/// decision process selected that the kernel does not hold, because their
/// `NEXT_HOP` did not resolve or the kernel refused them.
#[allow(clippy::cast_precision_loss)]
pub fn set_fib_routes_uninstalled(afi: &'static str, count: usize) {
    metrics::gauge!("ironbgpd_bgp_fib_routes_uninstalled", "afi" => afi).set(count as f64);
}

/// Set the counts of the kernel FIB snapshot, the daemon's copy of the table
/// next hops are resolved in: `ironbgpd_fib_snapshot_losses_total`,
/// `ironbgpd_fib_snapshot_resyncs_total` and
/// `ironbgpd_fib_snapshot_checks_total{result}`. The supervisor keeps the
/// totals, so they are set, not added to.
pub fn set_fib_snapshot_counts(
    losses: u64,
    resyncs: u64,
    checks: ironbgp_sys::fib::SnapshotChecks,
) {
    metrics::counter!("ironbgpd_fib_snapshot_losses_total").absolute(losses);
    metrics::counter!("ironbgpd_fib_snapshot_resyncs_total").absolute(resyncs);
    for (result, count) in [
        ("matched", checks.matched),
        ("diverged", checks.diverged),
        ("inconclusive", checks.inconclusive),
        ("failed", checks.failed),
    ] {
        metrics::counter!("ironbgpd_fib_snapshot_checks_total", "result" => result).absolute(count);
    }
}

/// Counts a management request refused for who sent it. `reason` comes from a
/// closed set (`management::gate`).
pub fn on_management_request_denied(reason: &'static str) {
    metrics::counter!("ironbgpd_management_requests_denied_total", "reason" => reason).increment(1);
}

/// Counts a kernel FIB write that failed.
pub fn on_fib_write_failed(afi: &'static str, op: FibOp) {
    metrics::counter!(
        "ironbgpd_bgp_fib_write_failures_total",
        "afi" => afi,
        "op" => op.label()
    )
    .increment(1);
}

/// Counts a route the kernel could not be given, or could not be rid of, as it
/// starts to fail. `reason` comes from a closed set (`fib::failure_log`).
pub fn on_fib_failure(afi: &'static str, reason: &'static str) {
    metrics::counter!(
        "ironbgpd_bgp_fib_failures_total",
        "afi" => afi,
        "reason" => reason
    )
    .increment(1);
}

/// Increment `ironbgpd_bgp_import_policy_rejected_total{peer}` by `count`
/// routes rejected by import policy (`Decision::Reject`/`Decision::Next`) in
/// one batch.
///
/// Deliberately excludes: RFC 7999 BLACKHOLE-community routes (bypass policy
/// entirely by design), RFC 4271 transport-level drops, and export-side
/// policy rejects (not yet instrumented, #242). This metric answers
/// "is my import policy rejecting routes I expect to accept," not "how many
/// routes total did I not use."
///
/// `count` is a batch total (matches the granularity of the existing
/// `tracing::debug!(accepted, rejected, ...)` line these call sites already
/// compute) and combines v4+v6 into one series, matching
/// `adj_rib_in_prefixes{peer}`'s convention. A `count` of `0` is a no-op — it
/// does not create a zero-delta series, matching `on_update_sent`'s "only
/// call when something real happened" granularity.
pub fn on_import_reject(peer: IpAddr, count: usize) {
    if count == 0 {
        return;
    }
    metrics::counter!("ironbgpd_bgp_import_policy_rejected_total", "peer" => peer.to_string())
        .increment(count as u64);
}

/// Increment `ironbgpd_bgp_unnegotiated_family_discarded_total` for one
/// discarded part of an UPDATE (ADR-057). `family` and `kind` come from closed
/// sets (`family_gate::FamilyLabel`, `family_gate::Kind`), so a peer cannot
/// create a series per AFI/SAFI pair.
pub fn on_unnegotiated_discard(peer: IpAddr, family: &'static str, kind: &'static str) {
    metrics::counter!(
        "ironbgpd_bgp_unnegotiated_family_discarded_total",
        "peer" => peer.to_string(),
        "family" => family,
        "kind" => kind
    )
    .increment(1);
}

/// Increment `ironbgpd_bgp_nlri_ignored_total` for `count` announced prefixes
/// from `peer`. `reason` is `semantic` (RFC 4271 §6.3, `daemon::ingress`).
pub fn on_nlri_ignored(peer: IpAddr, reason: &'static str, count: usize) {
    metrics::counter!(
        "ironbgpd_bgp_nlri_ignored_total",
        "peer" => peer.to_string(),
        "reason" => reason
    )
    .increment(count as u64);
}

/// Increment `ironbgpd_bgp_routes_refused_total` for `count` announced routes
/// from `peer`. `reason` comes from a closed set (`refused_routes::Reason`).
pub fn on_routes_refused(peer: IpAddr, reason: &'static str, count: usize) {
    if count > 0 {
        metrics::counter!(
            "ironbgpd_bgp_routes_refused_total",
            "peer" => peer.to_string(),
            "reason" => reason
        )
        .increment(count as u64);
    }
}

/// Increment `ironbgpd_bgp_routes_not_sent_total` for `count` routes kept from
/// `peer`. `reason` comes from a closed set (`unsent_routes::Reason`).
pub fn on_routes_not_sent(peer: IpAddr, afi: &'static str, reason: &'static str, count: usize) {
    metrics::counter!(
        "ironbgpd_bgp_routes_not_sent_total",
        "peer" => peer.to_string(),
        "afi" => afi,
        "reason" => reason
    )
    .increment(count as u64);
}

/// Count one ROUTE-REFRESH from `peer` that is answered. `family` comes from a
/// closed set (`family_gate::FamilyLabel`).
pub fn on_route_refresh(peer: IpAddr, family: &'static str) {
    metrics::counter!(
        "ironbgpd_bgp_route_refresh_requests_total",
        "peer" => peer.to_string(),
        "family" => family
    )
    .increment(1);
}

/// Count one End-of-RIB from `peer` for a negotiated family (`family` as in
/// [`on_route_refresh`]).
pub fn on_end_of_rib_received(peer: IpAddr, family: &'static str) {
    metrics::counter!(
        "ironbgpd_bgp_end_of_rib_received_total",
        "peer" => peer.to_string(),
        "family" => family
    )
    .increment(1);
}

/// Increment `ironbgpd_bgp_otc_leak_rejected_total` for one route from `peer`
/// that RFC 9234 §5's ingress rules made ineligible (`otc_drops`).
pub fn on_otc_leak_rejected(peer: IpAddr, afi: &'static str) {
    metrics::counter!(
        "ironbgpd_bgp_otc_leak_rejected_total",
        "peer" => peer.to_string(),
        "afi" => afi
    )
    .increment(1);
}

/// Increment `ironbgpd_bgp_otc_egress_blocked_total` for one route RFC 9234 §5
/// kept from `peer` (`otc_drops`). `reason` is `member_as`.
pub fn on_otc_egress_blocked(peer: IpAddr, afi: &'static str, reason: &'static str) {
    metrics::counter!(
        "ironbgpd_bgp_otc_egress_blocked_total",
        "peer" => peer.to_string(),
        "afi" => afi,
        "reason" => reason
    )
    .increment(1);
}

/// Add `count` to `ironbgpd_bgp_gr_stale_routes_removed_total`: Graceful
/// Restart stale routes of `peer` deleted because the peer did not refresh
/// them. `family` and `reason` come from closed sets (`ipv4_unicast` /
/// `ipv6_unicast`; `end_of_rib` / `stale_timer`). A `count` of `0` is a no-op.
pub fn on_gr_stale_removed(peer: IpAddr, family: &'static str, reason: &'static str, count: usize) {
    if count == 0 {
        return;
    }
    metrics::counter!(
        "ironbgpd_bgp_gr_stale_routes_removed_total",
        "peer" => peer.to_string(),
        "family" => family,
        "reason" => reason
    )
    .increment(count as u64);
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    use super::*;

    fn peer(n: u8) -> IpAddr {
        IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, n))
    }

    /// Runs `f` against a fresh, isolated recorder and returns every emitted
    /// metric as `(metric_name, sorted_labels) -> DebugValue`.
    fn capture(f: impl FnOnce()) -> HashMap<(String, Vec<(String, String)>), DebugValue> {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, f);
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .map(|(composite_key, _unit, _desc, value)| {
                let key = composite_key.key();
                let mut labels: Vec<(String, String)> = key
                    .labels()
                    .map(|l| (l.key().to_string(), l.value().to_string()))
                    .collect();
                labels.sort();
                ((key.name().to_string(), labels), value)
            })
            .collect()
    }

    #[test]
    fn established_sets_session_up_and_increments_counter() {
        let snap = capture(|| on_session_established(peer(1)));

        let labels = vec![("peer".to_string(), "10.0.0.1".to_string())];
        assert_eq!(
            snap.get(&("ironbgpd_bgp_session_up".to_string(), labels.clone())),
            Some(&DebugValue::Gauge(1.0.into()))
        );
        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_sessions_established_total".to_string(),
                labels.clone()
            )),
            Some(&DebugValue::Counter(1))
        );
        assert!(snap.contains_key(&(
            "ironbgpd_bgp_session_established_timestamp_seconds".to_string(),
            labels
        )));
    }

    #[test]
    fn terminated_clears_session_up_and_rib_gauges() {
        let snap = capture(|| {
            on_session_established(peer(1));
            set_adj_rib_in(peer(1), 4);
            set_adj_rib_out(peer(1), 4);
            on_session_terminated(peer(1), &TerminationReason::Unclean);
        });

        let labels = vec![("peer".to_string(), "10.0.0.1".to_string())];
        assert_eq!(
            snap.get(&("ironbgpd_bgp_session_up".to_string(), labels.clone())),
            Some(&DebugValue::Gauge(0.0.into())),
            "session_up must be reset to 0 on termination"
        );
        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_adj_rib_in_prefixes".to_string(),
                labels.clone()
            )),
            Some(&DebugValue::Gauge(0.0.into())),
            "adj_rib_in must be zeroed so stale route counts don't linger"
        );
        assert_eq!(
            snap.get(&("ironbgpd_bgp_adj_rib_out_prefixes".to_string(), labels)),
            Some(&DebugValue::Gauge(0.0.into())),
            "adj_rib_out must be zeroed so stale route counts don't linger"
        );
    }

    #[test]
    fn terminated_reason_is_labeled_correctly() {
        use ironbgp_session::message::{NotificationError, NotificationMessage};

        for (reason, expected_label) in [
            (TerminationReason::Unclean, "unclean"),
            (TerminationReason::OperatorStop(None), "operator_stop"),
            (
                TerminationReason::NotificationSent(NotificationMessage {
                    error: NotificationError::HoldTimerExpired,
                    data: vec![],
                }),
                "notification_sent",
            ),
            (
                TerminationReason::SendHoldTimerExpired,
                "send_hold_timer_expired",
            ),
        ] {
            let snap = capture(|| on_session_terminated(peer(1), &reason));
            let labels = vec![
                ("peer".to_string(), "10.0.0.1".to_string()),
                ("reason".to_string(), expected_label.to_string()),
            ];
            assert_eq!(
                snap.get(&("ironbgpd_bgp_sessions_terminated_total".to_string(), labels)),
                Some(&DebugValue::Counter(1)),
                "reason={expected_label}"
            );
        }
    }

    #[test]
    fn route_update_increments_counter_and_adj_rib_in_gauge_takes_latest() {
        let snap = capture(|| {
            on_route_update(peer(2));
            set_adj_rib_in(peer(2), 3);
            on_route_update(peer(2));
            set_adj_rib_in(peer(2), 5);
        });

        let labels = vec![("peer".to_string(), "10.0.0.2".to_string())];
        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_updates_received_total".to_string(),
                labels.clone()
            )),
            Some(&DebugValue::Counter(2)),
            "counter increments once per call"
        );
        assert_eq!(
            snap.get(&("ironbgpd_bgp_adj_rib_in_prefixes".to_string(), labels)),
            Some(&DebugValue::Gauge(5.0.into())),
            "gauge reflects the most recent value, not a sum"
        );
    }

    #[test]
    fn rib_size_setters_set_loc_rib_and_per_peer_adj_rib_out() {
        let snap = capture(|| {
            set_loc_rib_sizes(10, 2);
            set_adj_rib_out(peer(1), 7);
            set_adj_rib_out(peer(2), 0);
        });

        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_loc_rib_prefixes".to_string(),
                vec![("afi".to_string(), "ipv4".to_string())]
            )),
            Some(&DebugValue::Gauge(10.0.into()))
        );
        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_loc_rib_prefixes".to_string(),
                vec![("afi".to_string(), "ipv6".to_string())]
            )),
            Some(&DebugValue::Gauge(2.0.into()))
        );
        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_adj_rib_out_prefixes".to_string(),
                vec![("peer".to_string(), "10.0.0.1".to_string())]
            )),
            Some(&DebugValue::Gauge(7.0.into()))
        );
        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_adj_rib_out_prefixes".to_string(),
                vec![("peer".to_string(), "10.0.0.2".to_string())]
            )),
            Some(&DebugValue::Gauge(0.0.into())),
            "a peer with zero advertised routes still gets an explicit 0 gauge, \
             not a missing metric"
        );
    }

    #[test]
    fn register_peer_creates_zeroed_gauges_for_a_peer_with_no_prior_events() {
        let snap = capture(|| register_peer(peer(3)));

        let labels = vec![("peer".to_string(), "10.0.0.3".to_string())];
        assert_eq!(
            snap.get(&("ironbgpd_bgp_session_up".to_string(), labels.clone())),
            Some(&DebugValue::Gauge(0.0.into())),
            "a configured-but-never-established peer must show as down, not be absent"
        );
        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_adj_rib_in_prefixes".to_string(),
                labels.clone()
            )),
            Some(&DebugValue::Gauge(0.0.into()))
        );
        assert_eq!(
            snap.get(&("ironbgpd_bgp_adj_rib_out_prefixes".to_string(), labels)),
            Some(&DebugValue::Gauge(0.0.into()))
        );
    }

    #[test]
    fn on_update_sent_increments_counter_once_per_call() {
        let snap = capture(|| {
            on_update_sent(peer(4));
            on_update_sent(peer(4));
            on_update_sent(peer(4));
        });

        let labels = vec![("peer".to_string(), "10.0.0.4".to_string())];
        assert_eq!(
            snap.get(&("ironbgpd_bgp_updates_sent_total".to_string(), labels)),
            Some(&DebugValue::Counter(3))
        );
    }

    #[test]
    fn shared_attribute_sets_are_published_per_kind() {
        let snap = capture(|| set_shared_attribute_sets(7, 2));
        for (kind, value) in [("received", 7.0), ("originated", 2.0)] {
            assert_eq!(
                snap.get(&(
                    "ironbgpd_rib_shared_attribute_sets".to_string(),
                    vec![("kind".to_string(), kind.to_string())]
                )),
                Some(&DebugValue::Gauge(value.into())),
                "{kind}"
            );
        }
    }

    #[test]
    fn stored_routes_are_published_per_table_and_records_once() {
        let snap = capture(|| set_stored_routes(50, 40, 3));
        for (table, value) in [("adj_rib_in", 50.0), ("loc_rib", 40.0)] {
            assert_eq!(
                snap.get(&(
                    "ironbgpd_rib_stored_routes".to_string(),
                    vec![("table".to_string(), table.to_string())]
                )),
                Some(&DebugValue::Gauge(value.into())),
                "{table}"
            );
        }
        assert_eq!(
            snap.get(&("ironbgpd_rib_attribute_records".to_string(), vec![])),
            Some(&DebugValue::Gauge(3.0.into()))
        );
    }

    #[test]
    fn memory_in_use_and_memory_held_are_published_apart() {
        let snap = capture(|| {
            set_memory_allocated(3);
            set_memory_resident(5);
        });
        for (name, value) in [
            ("ironbgpd_memory_allocated_bytes", 3.0),
            ("ironbgpd_memory_resident_bytes", 5.0),
        ] {
            assert_eq!(
                snap.get(&(name.to_string(), vec![])),
                Some(&DebugValue::Gauge(value.into())),
                "{name}"
            );
        }
    }

    #[test]
    fn peer_slots_are_published_per_family_and_state() {
        let snap = capture(|| set_peer_slots((3, 4), (1, 2)));
        for (afi, state, value) in [
            ("ipv4", "in_use", 3.0),
            ("ipv4", "allocated", 4.0),
            ("ipv6", "in_use", 1.0),
            ("ipv6", "allocated", 2.0),
        ] {
            assert_eq!(
                snap.get(&(
                    "ironbgpd_rib_peer_slots".to_string(),
                    vec![
                        ("afi".to_string(), afi.to_string()),
                        ("state".to_string(), state.to_string())
                    ]
                )),
                Some(&DebugValue::Gauge(value.into())),
                "{afi} {state}"
            );
        }
    }

    #[test]
    fn update_originated_routes_sets_both_afi_gauges() {
        let snap = capture(|| update_originated_routes(3, 1));

        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_originated_routes".to_string(),
                vec![("afi".to_string(), "ipv4".to_string())]
            )),
            Some(&DebugValue::Gauge(3.0.into()))
        );
        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_originated_routes".to_string(),
                vec![("afi".to_string(), "ipv6".to_string())]
            )),
            Some(&DebugValue::Gauge(1.0.into()))
        );
    }

    #[test]
    fn update_originated_routes_reflects_latest_value_not_a_sum() {
        let snap = capture(|| {
            update_originated_routes(5, 5);
            update_originated_routes(2, 0);
        });
        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_originated_routes".to_string(),
                vec![("afi".to_string(), "ipv4".to_string())]
            )),
            Some(&DebugValue::Gauge(2.0.into())),
            "gauge must reflect the most recent set(), not accumulate"
        );
    }

    #[test]
    fn init_fib_routes_installed_sets_both_afi_gauges_to_zero() {
        let snap = capture(init_fib_routes_installed);
        for afi in ["ipv4", "ipv6"] {
            assert_eq!(
                snap.get(&(
                    "ironbgpd_bgp_fib_routes_installed".to_string(),
                    vec![("afi".to_string(), afi.to_string())]
                )),
                Some(&DebugValue::Gauge(0.0.into())),
                "afi={afi} must read a real 0 after init, not be missing"
            );
        }
    }

    #[test]
    fn the_snapshot_counts_are_published_each_as_itself() {
        let mut checks = ironbgp_sys::fib::SnapshotChecks::default();
        let zero = capture(|| set_fib_snapshot_counts(0, 0, checks));
        assert_eq!(zero.len(), 6, "every series exists at 0: {zero:?}");
        (checks.matched, checks.diverged) = (3, 4);
        (checks.inconclusive, checks.failed) = (5, 6);
        let snap = capture(|| {
            // Totals: published twice, counted once.
            set_fib_snapshot_counts(1, 2, checks);
            set_fib_snapshot_counts(1, 2, checks);
        });
        let expected = [
            ("losses", None, 1),
            ("resyncs", None, 2),
            ("checks", Some("matched"), 3),
            ("checks", Some("diverged"), 4),
            ("checks", Some("inconclusive"), 5),
            ("checks", Some("failed"), 6),
        ];
        let expected = expected.map(|(what, result, count)| {
            let labels = result.map(|r| ("result".to_string(), r.to_string()));
            (
                (
                    format!("ironbgpd_fib_snapshot_{what}_total"),
                    labels.into_iter().collect::<Vec<_>>(),
                ),
                DebugValue::Counter(count),
            )
        });
        assert_eq!(snap, HashMap::from(expected));
    }

    #[test]
    fn a_failed_fib_write_is_counted_by_family_and_operation() {
        let snap = capture(|| {
            on_fib_write_failed("ipv4", FibOp::Install);
            on_fib_write_failed("ipv4", FibOp::Blackhole);
            on_fib_write_failed("ipv6", FibOp::Withdraw);
            on_fib_write_failed("ipv6", FibOp::WithdrawBlackhole);
        });
        for (afi, op) in [
            ("ipv4", "install"),
            ("ipv4", "blackhole"),
            ("ipv6", "withdraw"),
            ("ipv6", "withdraw_blackhole"),
        ] {
            assert_eq!(
                snap.get(&(
                    "ironbgpd_bgp_fib_write_failures_total".to_string(),
                    vec![
                        ("afi".to_string(), afi.to_string()),
                        ("op".to_string(), op.to_string())
                    ]
                )),
                Some(&DebugValue::Counter(1)),
                "{afi} {op}"
            );
        }
        assert_eq!(snap.len(), 4, "and nothing else: {snap:?}");
    }

    #[test]
    fn on_import_reject_increments_counter_by_count() {
        let snap = capture(|| on_import_reject(peer(1), 3));
        let labels = vec![("peer".to_string(), "10.0.0.1".to_string())];
        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_import_policy_rejected_total".to_string(),
                labels
            )),
            Some(&DebugValue::Counter(3))
        );
    }

    #[test]
    fn on_import_reject_accumulates_across_calls() {
        let snap = capture(|| {
            on_import_reject(peer(1), 2);
            on_import_reject(peer(1), 5);
        });
        let labels = vec![("peer".to_string(), "10.0.0.1".to_string())];
        assert_eq!(
            snap.get(&(
                "ironbgpd_bgp_import_policy_rejected_total".to_string(),
                labels
            )),
            Some(&DebugValue::Counter(7)),
            "counter accumulates, unlike a gauge"
        );
    }

    #[test]
    fn on_import_reject_zero_count_does_not_create_a_series() {
        let snap = capture(|| on_import_reject(peer(1), 0));
        let labels = vec![("peer".to_string(), "10.0.0.1".to_string())];
        assert!(
            !snap.contains_key(&(
                "ironbgpd_bgp_import_policy_rejected_total".to_string(),
                labels
            )),
            "a batch that rejected nothing must not create a zero-delta series"
        );
    }
}
