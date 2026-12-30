# Logging

> **You'll need to know:** what a [session](../glossary.md#session) and a
> [NOTIFICATION](../glossary.md#notification) are.

The daemon writes its log to standard output, one line per event. This page
says which events are logged at which level, the names of the fields they
carry, how to choose what is logged, and what that costs. The decisions are
[ADR-078](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-078--with-rust_log-unset-the-daemon-logs-warn-and-above)
,
[ADR-079](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-079--logging-conventions-session-lines-on-by-default-nothing-per-route-or-per-message-above-debug)
,
[ADR-080](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-080--per-route-lines-at-debug-a-timed-summary-at-info-syslog-through-the-journal)
and
[ADR-094](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-094--log-lines-go-through-a-bounded-queue-to-a-thread-of-their-own-at-the-bound-they-are-dropped-counted-and-reported).

## What is logged by default

With `RUST_LOG` unset or empty, the daemon logs:

- every **WARN** and **ERROR** line,
- the **session lines** at INFO: each session established, each session that
  ends, each NOTIFICATION sent or received, and why a connection to a peer
  failed, and
- the **originated-route summary** at INFO: at most one line every 10 s,
  only when the API changed the originated routes.

That is the filter `warn,ironbgpd::session=info,ironbgpd::route=info`.
Its volume follows the number of sessions and how often they change, and
the clock; not the size of the routing table. Other INFO lines (startup,
`daemon ready`, the stop) need `RUST_LOG=info`. The line for each route
originated or withdrawn is DEBUG: see [Per-route lines](#per-route-lines).

## Levels

| Level | What it is for | How many |
|---|---|---|
| ERROR | The daemon cannot do something it must: a lost required task, a kernel route journal it cannot write | One per fault |
| WARN | Something to look at: a session that ended without anyone here asking for it, a NOTIFICATION for an error, refused input, a limit near or reached | One per event; some once per route while a fault lasts (a kernel install refused for each route) |
| INFO | Something that changed and that an operator follows: a session up or ended on request, startup and stop, Graceful Restart transitions, a peer or policy change through the API | One per event, **never one per route, per UPDATE or per API call** |
| DEBUG | Detail for diagnosis: one line per received UPDATE, per origination call, per route originated or withdrawn | Grows with the table and with what the peer and the controller send |
| TRACE | Wire-level detail | |

The rule that keeps INFO safe at any table size: a line that would be written
once per route, per UPDATE message or per management call is DEBUG or below.
Issue #258 moved the last INFO lines of that kind to DEBUG: the per-UPDATE
summary and the five origination calls' lines.

## The session lines

All on the target `ironbgpd::session`.

| Message | Level | When |
|---|---|---|
| `session established` | INFO | A session reaches Established |
| `session down` | INFO when this daemon was asked to stop it (`reason=operator_stop`); WARN otherwise | An Established session ends |
| `NOTIFICATION received` | WARN | The peer sent a NOTIFICATION, in any state |
| `NOTIFICATION sent` | INFO for an administrative Cease (Administrative Shutdown or Reset, Peer De-configured, Other Configuration Change, Connection Collision Resolution, or a Hard Reset that carries one of these); WARN for every other code | This daemon sends a NOTIFICATION, in any state |
| `connection to the peer failed` | INFO for the first failure, a change of `cause` or `fsm_state`, and once an hour while it lasts; DEBUG for the rest | A connection, or an attempt at one, fails before the session is Established |

`connection to the peer failed` is at INFO at most five times in any hour for
each peer, besides the first failure after the session was started or was last
Established. So a cause that alternates on every attempt writes at most 120
lines a day, and a peer that is simply down about 24. `failures` counts those
left out too. It is not logged for a stop, for a connection ended with a
NOTIFICATION, or for one the peer gave up for another connection
(RFC 4271 §6.8). [Troubleshooting](troubleshooting.md#a-session-wont-establish)
says what each cause means ([ADR-095](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md)).

The NOTIFICATION lines cover sessions that never reach Established: a peer that
refuses our OPEN with `OPEN Message Error/Bad Peer AS` logs a
`NOTIFICATION received` line on each attempt, and no `session down`.

They also cover a collision candidate: a second connection from the peer
(RFC 4271 §6.8) that is staged beside the session's own until one of them is
chosen. Its NOTIFICATION lines have the same levels and names, with
`connection="collision_candidate"` and no `fsm_state`; the session's own lines
have no `connection` field.

A session that ends after a NOTIFICATION logs both lines:

```text
WARN session{peer=192.0.2.1 peer_as=64496}: ironbgpd::session: NOTIFICATION received peer=192.0.2.1 fsm_state=Established error_code=6 error_subcode=2 notification=Cease/Administrative Shutdown
WARN ironbgpd::session: session down peer=192.0.2.1 peer_as=64496 reason="notification" error_code=6 error_subcode=2 notification=Cease/Administrative Shutdown routes="withdrawn"
```

`notification` is the code and subcode by their registered names (RFC 4271
§4.5, RFC 4486 §3 and the IANA registries); a value with no name is
`Unknown`. A Hard Reset (RFC 8538) carries the NOTIFICATION that gives the
reason, and the names of both are shown: `Cease/Hard Reset (Cease/Maximum Number
of Prefixes Reached)`. A Shutdown Communication (RFC 9003) the peer sent is logged on its
own line, escaped.

## Malformed UPDATEs

When a peer's UPDATE has a malformed path attribute, the daemon handles it as RFC 7606
says and logs the error at WARN. The peer decides how many there are, so the lines are
bounded, and `ironbgp_session_malformed_attributes_total` counts every one
([ADR-097](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md)):

| Message | Level | When |
|---|---|---|
| `RFC 7606: malformed path attribute` | WARN for the first five errors in any hour from each peer; DEBUG for the rest | Each error |
| `RFC 7606: more malformed path attributes, not logged one by one; ...` | WARN | Ten minutes after the first error that was left out, and when the session is removed or the daemon stops: how many there were |
| `RFC 7606: malformed UPDATE` | DEBUG | Each malformed UPDATE: the whole message and all its prefixes |

```text
WARN session{peer=192.0.2.1 peer_as=64496}: ironbgp_session::transport::malformed_log: RFC 7606: malformed path attribute peer=192.0.2.1 type_code=1 action="treat_as_withdraw" detail="ORIGIN must be exactly 1 byte" nlri=198.51.100.0/24 nlri_count=1 update_octets=32 update=ffffffffffffffffffffffffffffffff00200200000005400102000018c63364
WARN session{peer=192.0.2.1 peer_as=64496}: ironbgp_session::transport::malformed_log: RFC 7606: more malformed path attributes, not logged one by one; ironbgp_session_malformed_attributes_total counts them by type and action peer=192.0.2.1 count=203 seconds=600 last_type_code=2 last_action="treat_as_withdraw" last_detail="AS_SET or AS_CONFED_SET in AS_PATH (RFC 9774 §3)"
```

That is at most 11 lines an hour from each peer, 264 a day, whatever it sends and however
often it reconnects, and one more when its session is removed or the daemon stops.

The WARN line names up to 8 of the prefixes the UPDATE announced (`nlri_count` is how many
there were) and holds its first 512 octets in hexadecimal. If `update_octets` is more than
that, set `RUST_LOG=warn,ironbgp_session::transport::malformed_log=debug` to log the whole
message the next time, without bound. That replaces the default filter, so add
`ironbgpd::session=info,ironbgpd::route=info` to keep its lines.

## Refused routes and connections

A peer also decides how many unusable routes it announces and how often it connects. Each one
is counted, and the WARN lines are bounded:

| Message | When | Counted in |
|---|---|---|
| `refusing announced routes: ...` | The first UPDATE with such routes from a peer, for each `reason` | `ironbgpd_bgp_routes_refused_total` |
| `more announced routes refused since the last line: ...` | At most once a minute for each peer and `reason`, while there are any: how many UPDATEs and prefixes. After a minute without one, the next is logged as a first one again | |
| `rejecting inbound BGP connection: ...`, `BGP collision: already established, ...`, `rejecting collision candidate: ...` and a collision candidate's NOTIFICATION lines | The first five connections in any hour from each peer | `ironbgp_session_connections_refused_total` |
| `accepting inbound BGP connection WITHOUT TCP MD5 authentication ...` | Likewise | `ironbgp_session_unauthenticated_connections_total` |
| `more connections from the peer refused, not logged one by one; ...`, `more inbound BGP connections refused or accepted without TCP MD5, ...` | Ten minutes after the first connection that was left out, and when the session or the listener ends: how many there were | |

```text
WARN ironbgpd::daemon::refused_routes: refusing announced routes: NEXT_HOP is the receiver's own address (RFC 4271 §6.3 (a)); further ones are summarised at most every 60s peer=192.0.2.1 reason="next_hop_own_address" prefixes=1000 first_prefixes=198.51.100.0/24,203.0.113.0/24 next_hop=192.0.2.2
```

A line names up to 8 of the UPDATE's prefixes; `prefixes` is how many there were. DEBUG has a
line for each UPDATE and each connection. A new session does not start the limits over. A
connection from an address that is no configured peer is only ever logged at DEBUG.

## Routes not sent or not installed

A burst of originated routes, a policy change or a missing privilege can keep every route of a
table from a peer or from the kernel. Each is counted, and its lines are bounded as above: the
first at once and in full, then at most one summary a minute with how many routes, also when the
burst is over. Each peer, address family and `reason` has its own first line. DEBUG has every
route.

| First line | Summary | Bounded for each | Counted in |
|---|---|---|---|
| `not advertising route: ...` (ERROR for `originator_unknown`, which is a defect) | `more routes not advertised since the last line: ...` | peer, `afi`, `reason` | `ironbgpd_bgp_routes_not_sent_total` |
| `not installed, though selected and advertised: ...`, `FIB install failed; ...`, `next hop does not resolve ...`, `next hop is this host itself; ...`, `FIB blackhole install failed: ...`, `FIB withdraw failed: ...`, `FIB blackhole withdraw failed: ...`, `kernel route not removed at shutdown: ...`, `removing a route left by a previous run failed: ...` | `more kernel routes failed since the last line: ...`, also when the daemon stops | `afi`, `reason` | `ironbgpd_bgp_fib_failures_total` |

```text
WARN ironbgpd::unsent_routes: not advertising route: its NEXT_HOP is the peer's own address (RFC 4271 section 5.1.3) and there is no local address, other than the peer's, to use instead; further ones are summarised at most every 60s peer=192.0.2.1 afi="ipv4" reason="peers_own_address" routes=1 prefix=198.51.100.0/24
WARN ironbgpd::unsent_routes: more routes not advertised since the last line: its NEXT_HOP is the peer's own address (RFC 4271 section 5.1.3) and there is no local address, other than the peer's, to use instead peer=192.0.2.1 afi="ipv4" reason="peers_own_address" routes=999
```

A summary does not repeat the kernel's error, so a second error within the minute is only at
DEBUG: `RUST_LOG=warn,ironbgpd::fib::failure_log=debug`.

## Messages a peer repeats

At INFO, so not in the default log:

| Message | When | Counted in |
|---|---|---|
| `re-advertising Adj-RIB-Out on ROUTE-REFRESH ...` | The first request (RFC 2918) from a peer for a family | `ironbgpd_bgp_route_refresh_requests_total` |
| `more ROUTE-REFRESH requests answered since the last line` | At most once a minute, with `count` | |
| `received IPv4 End-of-RIB marker ...`, `received IPv6 unicast End-of-RIB marker ...` | The first in each session | `ironbgpd_bgp_end_of_rib_received_total` |
| `another End-of-RIB from the peer in the same session; ...`, then `more repeated End-of-RIB markers since the last line` | The first repeat, then at most once a minute with `count` | |

## Management requests refused

`management request denied` and `management request refused: larger than the daemon takes; ...` are
WARN lines written at most every 10 seconds (for a denial, for each `reason`); `denied` or
`refused` is how many there were since the last one. `ironbgpd_management_requests_denied_total`
and `ironbgpd_grpc_requests_too_large_total` count every one. DEBUG has each.

## BGP listener errors

| Message | When | Counted in |
|---|---|---|
| `BGP listener cannot be bound again after a TCP MD5 key change; ...` | ERROR, at the first failure and then at most every 10 seconds; `attempts` is how many since the last line | `ironbgpd_bgp_listener_bind_failures_total` |
| `BGP listener bound again` | INFO, once, with how many attempts failed | |
| `BGP listener accept error` | WARN, at most every 10 seconds for each listener. The listener is still up | `ironbgpd_bgp_accept_errors_total` |

## A session that takes no commands

| Message | When | Counted in |
|---|---|---|
| `the session's command queue is full: ...` | WARN, for each command that has to wait for the peer's session to take it | `ironbgpd_session_command_queue_full_total` |
| `inbound BGP connection closed: the session's command queue is full; ...` | WARN, at most every 10 seconds for each listener; `connections` is how many since the last line | `ironbgpd_bgp_inbound_connections_dropped_total` |

Neither is expected. What to do: [Troubleshooting](troubleshooting.md#a-removed-peer-stays-listed).

## Per-route lines

The origination API can log each route it originates or withdraws, as the
replaced speaker did. On the target `ironbgpd::route`:

| Message | Level | Fields |
|---|---|---|
| `route originated` | DEBUG | `prefix` (as the table holds it, host bits cleared), `next_hop`, `afi` (`ipv4` or `ipv6`) |
| `route withdrawn` | DEBUG | `prefix`, `afi`. Logged for every prefix a withdrawal names, also one that was not originated |
| `originated routes changed` | INFO | `originated_ipv4`, `originated_ipv6` (routes originated, new or replaced), `withdrawn_ipv4`, `withdrawn_ipv6` (originated routes withdrawn), `total_ipv4`, `total_ipv6` (originated now), `seconds` since the previous summary |

The summary is written at most once every 10 s, and only when something
changed, so at most 8,640 lines a day whatever the controller does. Every
change is counted in exactly one summary.

To turn on the per-route lines and nothing else:

```text
RUST_LOG=warn,ironbgpd::session=info,ironbgpd::route=debug
```

Each line is written after its call has applied the route, off the state
lock. A batch call checks once whether the lines are on; when they are off it
copies and writes nothing per route.

**What they cost.** Measured on a full table of 2.9 million IPv4 routes
originated in batches of 100,000, release build, written to a file:
with the lines off the load took 3.18 s; with them on, 5.35 s. The lines
added 2.2 s, about 0.75 µs a route, and 719 MB of log, about 250 bytes a
line. Writing the 2.9 million lines alone took 2.6 s. With the lines off,
checking whether they are on costs nothing measurable. That was one run on one
machine (an i9-13900K desktop, pinned to 6 cores); expect the same order of magnitude, not
these numbers. The journal is slower than a file.

**What they do to the journal.** journald drops a service's lines beyond
`RateLimitBurst=` (10,000) in `RateLimitIntervalSec=` (30 s) by default
(journald.conf(5)): a full table's per-route lines would be mostly dropped,
with a line saying how many. If you send them to the journal, lift the limit
for the daemon's unit with `LogRateLimitIntervalSec=0` (systemd.exec(5)), and
size the journal for them; or send standard output to a file
(`StandardOutput=append:/var/log/ironbgpd.log`) and rotate it.

## When the log is not read

The daemon never waits for whoever reads its log (the journal, a container
runtime, a disk) to keep a session up or answer a change. Lines wait in a
queue in memory, at most 4 MiB, until they are written. If the reader stops or
falls behind for long enough to fill it, **new lines are dropped**. INFO and
DEBUG lines are dropped first, at half the queue; WARN at three quarters; ERROR
only when it is full.

| Sign | Meaning |
|---|---|
| `ironbgpd_log_queue_bytes` stays above 0 | Nobody is reading the log, or not fast enough |
| `ironbgpd_log_lines_dropped_total{reason="queue_full"}` rises | Lines are being dropped for that reason |
| `ironbgpd_log_lines_dropped_total{reason="write_failed"}` rises | Standard output cannot be written: the pipe is closed, or the disk behind the file is full |
| Log: `log lines were lost` with `queue_full` and `write_failed`, at WARN on the target `ironbgpd::log` | The log has a gap here of that many lines. Written once the log can be written again |

Both metrics are refreshed each second. Dropped lines mean the log is
incomplete, **not** that routing was affected: look at the metrics and the API
for what happened meanwhile. Then repair the reader: `systemctl status
systemd-journald`, the container runtime's log driver, or the disk. If it is
healthy, the daemon logs more than it can take: lower `RUST_LOG`.

Per-route lines of a batch wait for a reader that is slow but reading, and the
batch call waits with them. If the reader takes nothing for a second, the rest
of that batch's lines can be dropped.

When the daemon stops, or fails to start, it waits up to 2 s for its last lines
to be read. If the reader is stuck they are lost, and a stop takes those 2 s on
top of `shutdown_deadline`. A process that is killed (SIGKILL, the kernel's OOM
killer) or aborts loses the lines it had not written yet.

## Panics

A panic is a defect in the daemon. Each is one ERROR line on the target
`ironbgpd::panic`, whatever `RUST_LOG` says:

```text
ERROR session{peer=192.0.2.1 peer_as=64496}: ironbgpd::panic: ironbgpd panicked panic_message="..." thread="tokio-runtime-worker" location=crates/ironbgp-session/src/transport/mod.rs:100:9 backtrace=Backtrace [{ fn: "..." }, ...]
```

| Field | Meaning |
|---|---|
| `panic_message` | What it says, on one line: a newline in it is written `\n`. Cut after 4 KiB |
| `thread` | The name of the thread |
| `location` | File, line and column. Never cut |
| `backtrace` | The functions that were running, innermost first. A release build has no line numbers here. `RUST_BACKTRACE` makes no difference |
| `not_logged` | Present when panics at the same location were only counted since its last line: a location is logged at most ten times a minute |

The line is at most 16 KiB, so that neither Docker's log driver, containerd nor
the journal splits it. What does not fit is left off the end of the backtrace,
which then ends in `(cut)`.

What the panic does depends on where it was, and an ERROR line of its own says
so: a session's task is replaced, and the loss of a
[required task](health.md) ends the process.

The line is on **standard error** instead when the log cannot take it: the panic
was in the code that writes the log, the log's queue is full, or standard output
cannot be written. Collect both streams; systemd and container runtimes do.

`ironbgpd_panics_total` counts every panic, logged or not. An alert:

```yaml
- alert: IronbgpdPanicked
  expr: increase(ironbgpd_panics_total[10m]) > 0
  labels:
    severity: critical
  annotations:
    summary: "ironbgpd panicked: search its log for `ironbgpd panicked`"
```

It misses a panic that ended the process before the next scrape, so alert on
restarts too (the unit's restart count, or the container's).

**Not reported here**, because the process ends without running any of its own
code: the kernel's out-of-memory killer and any other SIGKILL, a failed memory
allocation, and a stack overflow. Look in the kernel log and at the unit's exit
status (`systemctl status ironbgpd`). A failed allocation and a stack overflow
leave a short message on standard error.

`ironbgpd check` and `ironbgpd sidecar` print a panic as Rust does by default, on
standard error.

## Field names

These names are stable; search and alert on them.

| Field | Meaning |
|---|---|
| `peer` | The peer's address |
| `peer_as` | The peer's AS: configured (`session` span, `session down`) or from its OPEN (`session established`) |
| `peer_bgp_id` | The peer's BGP Identifier |
| `local_address` | This side's address on the session's connection |
| `hold_time` | The negotiated hold time, in seconds |
| `reason` | Why a session ended: `notification` (received), `notification_sent`, `unclean` (the connection was lost with no NOTIFICATION), `send_hold_timer_expired`, `operator_stop`. The same values as the `reason` label of `ironbgpd_bgp_sessions_terminated_total` |
| `error_code`, `error_subcode` | A NOTIFICATION's code and subcode, as numbers |
| `notification` | The same, by name: `Cease/Administrative Shutdown`. After a Hard Reset, in parentheses, the reason it carries (`no reason given` if none) |
| `prefix_limit` | The address family and limit a peer's maximum-prefix Cease stated, if it did: `IPv4 unicast 1000` |
| `routes` | What became of the peer's routes at `session down`: `withdrawn`, or kept as stale for Graceful Restart (`stale_ipv4`, `stale_ipv6`, `stale_ipv4_ipv6`, with `restart_time` in seconds) |
| `fsm_state` | The session's state when a NOTIFICATION was received on its own connection, or when a connection failed |
| `cause` | Why a connection failed: the operating system's error, or what the peer did |
| `next_attempt` | When this daemon tries the connection again: `in 120s` (the time left on the timer that is armed, after jitter, so for `connect_retry_time = 120` it is 90 to 120 s), `under way`, or `not scheduled` |
| `failures` | Failed connections since the session was started or was last Established, this one included |
| `type_code` | A malformed path attribute's type code, as received |
| `action` | What RFC 7606 asks for that error: `treat_as_withdraw`, `attribute_discard` or `session_reset`. The same values as the metric's label |
| `nlri`, `nlri_count` | The prefixes a malformed UPDATE announced, and how many |
| `update`, `update_octets` | The malformed UPDATE in hexadecimal, header included, and its length |
| `connection` | `collision_candidate` on a NOTIFICATION line about a collision candidate; absent for the session's own connection |
| `prefix`, `next_hop`, `afi` | A route: its prefix, next hop and address family (`ipv4`, `ipv6`) |

## The session span

Every line from a session's task is logged inside a span named `session`
with the peer's `peer` and `peer_as`, so it can be told apart from another
session's, whatever its level:

```text
WARN session{peer=192.0.2.1 peer_as=64496}: ironbgp_session::transport: error reading from the peer ...
```

The span is created at ERROR level so that every filter that logs anything
enables it. Lines the daemon writes about a peer outside its session task
(`session down`, a route rejected on import) carry a `peer` field instead.

## Choosing what is logged

`RUST_LOG` replaces the default when it names at least one valid directive.
A directive is a level, or a target and a level.

| `RUST_LOG` | Logs |
|---|---|
| unset or empty | WARN and above, the session lines and the route summary (the default) |
| `warn,ironbgpd::session=info,ironbgpd::route=debug` | The default, and a line per route originated or withdrawn |
| `info` | Every INFO line too: startup, stop, Graceful Restart, API peer and policy changes. Safe at any table size; no per-route line |
| `warn,ironbgpd=debug` | DEBUG from the daemon: a line per received UPDATE, per origination call and per route |
| `info,ironbgpd=debug,ironbgp_session=debug` | What [Troubleshooting](troubleshooting.md) asks for |
| `error` | Errors only, not even the session lines |

A target matches every target that starts with it: `ironbgpd` includes
`ironbgpd::session`.

## Syslog

Run the daemon under systemd and let the journal carry its log to syslog.
That needs no setting in the daemon and nothing to install.

- Standard output goes to the journal by default (`StandardOutput=journal`).
  Set `SyslogIdentifier=ironbgpd` in the unit so syslog shows that name.
- The daemon knows its standard output is the journal from `JOURNAL_STREAM`,
  which systemd sets (systemd.exec(5)). It then starts each line with the
  syslog severity of its level, `<3>` ERROR, `<4>` WARN, `<6>` INFO, `<7>`
  DEBUG and TRACE (RFC 5424 §6.2.1). journald reads that prefix as the line's
  priority and removes it (`SyslogLevelPrefix=`, on by default), so a WARN
  line reaches syslog as `warning`, not as `info`. `journalctl -u ironbgpd
  -p warning` shows only WARN and ERROR.
- From the journal, the syslog daemon takes the lines: rsyslog with its
  `imjournal` module, or journald with `ForwardToSyslog=yes`
  (journald.conf(5)). Which one your distribution uses is its default; check
  it once.
- Colour escapes are written only to a terminal, never to the journal or a
  file.

A unit's logging part:

```ini
[Service]
ExecStart=/usr/local/bin/ironbgpd /etc/ironbgpd.toml
SyslogIdentifier=ironbgpd
# Only if the per-route lines are on (see Per-route lines above):
# LogRateLimitIntervalSec=0
```

In a container, use the runtime's log driver (Docker's `--log-driver=syslog`
or `journald`). There the daemon writes no priority prefix, so every line
has the driver's one priority; the level is still in the line's text.

The daemon has no syslog output of its own (RFC 5424 over a socket). It would
duplicate what the journal does, and add its own failure modes: a blocked or
lost socket, and a second rate limit. The decision is ADR-080.
