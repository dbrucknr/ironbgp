# Logging

> **You'll need to know:** what a [session](../glossary.md#session) and a
> [NOTIFICATION](../glossary.md#notification) are.

The daemon writes its log to standard output, one line per event. This page
says which events are logged at which level, the names of the fields they
carry, how to choose what is logged, and what that costs. The decisions are
[ADR-078](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-078--with-rust_log-unset-the-daemon-logs-warn-and-above)
and
[ADR-079](https://github.com/dbrucknr/pathvector/blob/main/DECISIONS.md#adr-079--logging-conventions-session-lines-on-by-default-nothing-per-route-or-per-message-above-debug).

## What is logged by default

With `RUST_LOG` unset or empty, the daemon logs:

- every **WARN** and **ERROR** line, and
- the **session lines** at INFO: each session established, each session that
  ends, and each NOTIFICATION sent or received.

That is the filter `warn,pathvectord::session=info`. Its volume follows the
number of sessions and how often they change, not the size of the routing
table. Other INFO lines (startup, `daemon ready`, the stop) need
`RUST_LOG=info`.

## Levels

| Level | What it is for | How many |
|---|---|---|
| ERROR | The daemon cannot do something it must: a lost required task, a kernel route journal it cannot write | One per fault |
| WARN | Something to look at: a session that ended without anyone here asking for it, a NOTIFICATION for an error, refused input, a limit near or reached | One per event; some once per route while a fault lasts (a kernel install refused for each route) |
| INFO | Something that changed and that an operator follows: a session up or ended on request, startup and stop, Graceful Restart transitions, a peer or policy change through the API | One per event, **never one per route, per UPDATE or per API call** |
| DEBUG | Detail for diagnosis: one line per received UPDATE, per origination call | Grows with the table and with what the peer and the controller send |
| TRACE | Wire-level detail | |

The rule that keeps INFO safe at any table size: a line that would be written
once per route, per UPDATE message or per management call is DEBUG or below.
Issue #258 moved the last INFO lines of that kind to DEBUG: the per-UPDATE
summary and the five origination calls' lines.

## The session lines

All on the target `pathvectord::session`.

| Message | Level | When |
|---|---|---|
| `session established` | INFO | A session reaches Established |
| `session down` | INFO when this daemon was asked to stop it (`reason=operator_stop`); WARN otherwise | An Established session ends |
| `NOTIFICATION received` | WARN | The peer sent a NOTIFICATION, in any state |
| `NOTIFICATION sent` | INFO for an administrative Cease (Administrative Shutdown or Reset, Peer De-configured, Other Configuration Change, Connection Collision Resolution, or a Hard Reset that carries one of these); WARN for every other code | This daemon sends a NOTIFICATION, in any state |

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
WARN session{peer=192.0.2.1 peer_as=64496}: pathvectord::session: NOTIFICATION received peer=192.0.2.1 fsm_state=Established error_code=6 error_subcode=2 notification=Cease/Administrative Shutdown
WARN pathvectord::session: session down peer=192.0.2.1 peer_as=64496 reason="notification" error_code=6 error_subcode=2 notification=Cease/Administrative Shutdown routes="withdrawn"
```

`notification` is the code and subcode by their registered names (RFC 4271
§4.5, RFC 4486 §3 and the IANA registries); a value with no name is
`Unknown`. A Shutdown Communication (RFC 9003) the peer sent is logged on its
own line, escaped.

## Field names

These names are stable; search and alert on them.

| Field | Meaning |
|---|---|
| `peer` | The peer's address |
| `peer_as` | The peer's AS: configured (`session` span, `session down`) or from its OPEN (`session established`) |
| `peer_bgp_id` | The peer's BGP Identifier |
| `local_address` | This side's address on the session's connection |
| `hold_time` | The negotiated hold time, in seconds |
| `reason` | Why a session ended: `notification` (received), `notification_sent`, `unclean` (the connection was lost with no NOTIFICATION), `send_hold_timer_expired`, `operator_stop`. The same values as the `reason` label of `pathvectord_bgp_sessions_terminated_total` |
| `error_code`, `error_subcode` | A NOTIFICATION's code and subcode, as numbers |
| `notification` | The same, by name: `Cease/Administrative Shutdown` |
| `routes` | What became of the peer's routes at `session down`: `withdrawn`, or kept as stale for Graceful Restart (`stale_ipv4`, `stale_ipv6`, `stale_ipv4_ipv6`, with `restart_time` in seconds) |
| `fsm_state` | The session's state when a NOTIFICATION was received on its own connection |
| `connection` | `collision_candidate` on a NOTIFICATION line about a collision candidate; absent for the session's own connection |

## The session span

Every line from a session's task is logged inside a span named `session`
with the peer's `peer` and `peer_as`, so it can be told apart from another
session's, whatever its level:

```text
WARN session{peer=192.0.2.1 peer_as=64496}: pathvector_session::transport: error reading from the peer ...
```

The span is created at ERROR level so that every filter that logs anything
enables it. Lines the daemon writes about a peer outside its session task
(`session down`, a route rejected on import) carry a `peer` field instead.

## Choosing what is logged

`RUST_LOG` replaces the default when it names at least one valid directive.
A directive is a level, or a target and a level.

| `RUST_LOG` | Logs |
|---|---|
| unset or empty | WARN and above, and the session lines (the default) |
| `info` | Every INFO line too: startup, stop, Graceful Restart, API peer and policy changes. Safe at any table size |
| `warn,pathvectord::session=info,pathvectord=debug` | DEBUG from the daemon: a line per received UPDATE and per origination call |
| `info,pathvectord=debug,pathvector_session=debug` | What [Troubleshooting](troubleshooting.md) asks for |
| `error` | Errors only, not even the session lines |

A target matches every target that starts with it: `pathvectord` includes
`pathvectord::session`.
