# 8. Safety rails and limits

> **You'll need to know:** chapters [2](02-session.md), [3](03-inbound.md) and
> [5](05-outbound.md) of this course (the session, a route's journey in and
> out), and the glossary entries for
> [KEEPALIVE](../glossary.md#keepalive), [hold time](../glossary.md#hold-time)
> and [RTR](../glossary.md#rtr).

**TL;DR**

1. ironbgpd is a chain of stages joined by queues of fixed size; when one is full, the stage behind it waits, and the wait travels back to the source.
2. Every limit must say what it protects and what happens at the limit: wait, refuse before applying anything, or drop, count and recover. Never lose state silently.
3. A size may change how fast ironbgpd is, never whether it is right. The RTR answer bound (ADR-077) is a worked example.

**What you'll be able to do after this**

- Name the overflow behaviour of a bound in the code: wait, refuse, or drop and recover.
- Explain why a full queue does not stop ironbgpd's KEEPALIVEs, and how a stalled consumer ends.
- For a given limit, find the invariant it protects, the test that drives past it and the metric that shows it being hit.
- Recognise the review smell "raise the number until the test passes", and say what to ask for instead.

## The picture: conveyor belts with limited space

Picture the daemon as a line of conveyor belts. Each belt has room for a
fixed number of boxes. A worker at the end of each belt takes a box, does its
job and puts the result on the next belt. When a belt is full, the worker
feeding it stops and waits; soon that worker's own belt fills, and the
worker before it waits too. This is
[backpressure](../glossary.md#back-pressure): a slow stage slows the stages in
front of it, all the way back to the source. Nothing piles up on the floor.

```text
  peer router ─TCP─▶ [session task] ─▶ ▭▭▭▭ ─▶ [event loop + RIBs] ─▶ ▭▭▭▭ ─▶ [pump] ─▶ ▭▭▭▭ ─▶ [session writer] ─TCP─▶ peer router
                        ▲  belt: 64 events          ▲                 one entry           belt: 16 UPDATEs
                        │                           │                 per prefix
  controller ─gRPC──────┼───────────────────────────┘
                        │
            full belt?  └─ stop reading the peer: TCP's own flow control tells the peer to slow down

  work flows ──────────────────────────────────────────────────────────────────────────────────────▶
  ◀────────────────────────────────────────────────────────── waiting flows back (backpressure)
```

The belts with their exact sizes are in
[the flow model](../how/flow-model.md#the-pipes); this chapter is about the
rules every belt follows.

## The rule: a size may affect performance, never correctness

A [bound](../glossary.md#bound) is any fixed limit in the code: a queue's
capacity, a batch size, a timeout, a retry count, a message size.
[ENGINEERING_PRINCIPLES.md](https://github.com/dbrucknr/ironbgp/blob/main/ENGINEERING_PRINCIPLES.md#let-work-flow-through-bounded-stages)
states the rule:

> **A size may affect performance, never correctness.** Every bound \[…\]
> states the invariant it protects and which of the overflow behaviours
> above applies when it is reached. A value chosen because it makes a test
> pass, or because current load stays under it, is not a justification:
> show that correctness holds at any value of at least one \[…\]. Test each
> bound by driving past it, not by keeping the test under it, and expose a
> metric that shows when it is hit.

The same section lists what a stage may do when its belt is full ("Design
the overflow"):

| At the bound, a stage may… | …but never |
|---|---|
| **wait** for room | lose state silently |
| **refuse**, before applying anything, with a documented error | grow without limit |
| **drop and count**, with a recovery that restores convergence | leave a stuck state |
| | break a protocol timer |

"Convergence" means every peer and the router end up holding the routes
they should. A connected session with a silently incomplete table is the
worst outcome, because nothing looks wrong.

When you review a change that raises a constant, ask four questions: what
invariant holds at *any* value of this constant? Which overflow behaviour
applies? Which test drives past it? Which metric shows it being hit? A
change that cannot answer the first has moved the failure, not removed it.

## The rails, one by one

Each row is a real bound, with the code that enforces it and the test that
drives past it.

| Bound | Invariant | At the bound | Proof |
|---|---|---|---|
| Session events held for a slow consumer: 64 (`EventBacklogLimit::DEFAULT`, [`transport/schedule.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/transport/schedule.rs)) | A session never holds more than 64 undelivered events, and its timers keep running | **Wait**: stop reading the peer. If the hold timer fires while 64 events are held and the peer is still sending, **reset** with Cease / Out of Resources (`fn on_hold_timer`, [`transport/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/transport/mod.rs)) | [`tests/deadline_supervision.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/tests/deadline_supervision.rs): `keepalives_continue_while_the_event_channel_is_full`, `permanent_consumer_stall_ends_in_a_bounded_overload_reset`; metric `ironbgp_session_event_backlog_resets_total` |
| One hold of the state lock by the pump: 4,096 prefixes or 2 ms (`HOLD_PREFIXES`, `HOLD_TIME`, [`daemon/outbound_queue.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/outbound_queue.rs)) | No other writer waits more than one hold for the lock | **Wait**: the prefix stays owed and the pump resumes in its next turn | ADR-068; metric `ironbgpd_state_lock_hold_seconds{kind="outbound_pump"}` |
| Management request size: 4 MiB (`MAX_REQUEST_BYTES`, [`grpc.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/grpc.rs)) | A request over the size limit changes nothing, and every accepted request can be answered within a client's default limit. (An accepted request is not all-or-nothing: see the batch row below.) | **Refuse** with `OUT_OF_RANGE` before the method runs | [`tests/originate_response_bound.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/tests/originate_response_bound.rs); metric `ironbgpd_grpc_requests_too_large_total`; [ADR-061](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-061--a-request-that-changes-state-is-answered-within-the-limit-it-was-sent-under) |
| Routes the API may originate, per family: `[daemon] max_originated_routes_v4`/`_v6`, no limit unless set ([`daemon/originated_limit.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/originated_limit.rs)) | The count never passes the limit, whatever requests run at once, and reaching it costs no route already originated | **Refuse** the whole call with `RESOURCE_EXHAUSTED` before any of it is written or applied. Withdrawals and changes to existing routes are accepted | [`grpc_originated_limit_tests.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/grpc_originated_limit_tests.rs): `requests_between_the_holds_of_a_batch_never_pass_the_limit`; metric `ironbgpd_originated_routes_refused_total`; [ADR-093](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md) |
| Management connections: `[daemon.management] max_connections`, 64, and 32 more that are starting ([`management/connections.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/management/connections.rs)) | No number of clients takes the file descriptors BGP needs, and connections that send nothing, or have no certificate, take no place from a client | **Refuse**: past `max_connections` the new connection is closed and the open ones stay; past 32 starting, the oldest of them is closed | `tests/management_flood.rs`; metric `ironbgpd_management_connections_refused_total`; [ADR-096](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-096--management-connections-and-requests-are-bounded-each-in-pools-that-cannot-starve-bgp-or-a-withdrawal) |
| Management requests worked on at once: 4 batches and 64 single changes of each kind, 48 reads, 8 `WatchRoutes` ([`management/request_limits.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/management/request_limits.rs)) | The memory of requests in flight is bounded, and a withdrawal never waits for a place that an origination holds | **Refuse** with `ABORTED` before the message is read, so nothing is applied | `a_withdrawal_gets_through_while_everything_else_is_at_its_limit`; metric `ironbgpd_management_requests_refused_total`; [ADR-096](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-096--management-connections-and-requests-are-bounded-each-in-pools-that-cannot-starve-bgp-or-a-withdrawal) |
| Connections to `/metrics`, and to `/livez` and `/readyz`: 16 each ([`supervision/http.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/supervision/http.rs)) | As for management connections | **Refuse**: the new connection is closed. Each has a deadline, 10 s and 2 s | `tests/management_flood.rs`; metric `ironbgpd_http_connections_refused_total`; [ADR-096](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-096--management-connections-and-requests-are-bounded-each-in-pools-that-cannot-starve-bgp-or-a-withdrawal) |
| A management batch's hold: 4,096 entries or 2 ms (`HoldLimits::DAEMON`, [`grpc_batch.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/grpc_batch.rs)) | A single block waits for at most one hold of a batch, whatever the batch's size | **Wait** (taking turns). A batch stopped part way by a shutdown fails with `UNAVAILABLE`, naming how many of its first entries were applied | `a_single_change_does_not_wait_for_a_batch_of_the_largest_size` in `tests/originate_response_bound.rs`; [ADR-064](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-064--a-management-batch-is-applied-in-bounded-holds-in-request-order-and-is-not-atomic) |
| BGP message size received: 4,096 octets, or 65,535 with Extended Message (RFC 8654) (`MAX_LEN`, `MAX_LEN_EXTENDED`, [`message/header.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/message/header.rs)) | No message larger than negotiated is buffered | **Refuse**: the length is checked from the header before the body is read (`fn decode` in [`framing/mod.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/framing/mod.rs)), and the session sends Message Header Error / Bad Message Length (RFC 4271 §6.1; `DecodeFailure::classify` in [`message/decode_failure.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/src/message/decode_failure.rs)) | `test_decode_length_too_large_is_error` in `framing/mod.rs` |
| BGP message size sent: the same limits, per peer | A route that does not fit one UPDATE is never sent cut short | **Refuse** for that peer: not advertised, and withdrawn if it was (RFC 4271 §9.2, RFC 8654 §4) | [`daemon/oversized_route_tests.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/oversized_route_tests.rs) |
| Routes accepted from a peer: `max_prefixes_v4`, `max_prefixes_v6` (per peer, off by default) | A peer cannot make the daemon hold more of its routes than configured | **Refuse**: Cease / Maximum Number of Prefixes Reached (RFC 4486 §4), inside a Hard Reset when the N bit was exchanged; the peer's routes are deleted; the session stays down, or restarts after `max_prefixes_restart` seconds (`fn apply_update` in [`daemon/route.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/route.rs), `fn max_prefix_cease`) | `daemon/tests/max_prefix.rs`, `daemon/max_prefix_teardown_tests.rs`, `a_max_prefix_latch_is_cleared_by_a_restart` |
| Route watcher (`WatchRoutes`): no count of events. Per subscriber, the prefixes its client holds and those it is owed, each once ([`daemon/route_watch.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/route_watch.rs)) | A slow watcher never slows the daemon, and catches up with the table at any rate of change; its memory is at most twice the largest the table has been | **Nothing to overflow**: a prefix changed again before it is sent is still one entry, sent as it then is; one that came and went unseen is dropped | `a_slow_watcher_converges_after_sustained_churn`, `a_watcher_behind_holds_memory_bounded_by_the_table` in [`grpc_watch_tests.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/grpc_watch_tests.rs); metric `ironbgpd_watch_routes_pending_prefixes`; ADR-083 |
| Peer watcher (`WatchPeers`): 1,024 signals (`broadcast::channel(1024)` in [`daemon/state.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/daemon/state.rs)), and per subscriber the last state it was sent of each peer | A slow watcher never slows the daemon, and catches up with the peers at any rate of change | **Nothing to overflow**: a signal says only that something may have changed. The subscriber reads the peers once for all the signals waiting, and is sent those that differ; a removal whose signal was lost shows by the peer's absence | `route_changes_do_not_cut_a_subscriber_off`, `a_removal_is_sent_though_its_signal_was_lost` in [`grpc_peer_watch_tests.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/grpc_peer_watch_tests.rs) |
| Log lines waiting to be written: 4 MiB (`LIMIT` in [`log_queue.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/src/log_queue.rs)) | Whoever reads the log can never hold up a session or the state lock | **Drop and recover**: the line is dropped, DEBUG and INFO first, ERROR last, and the loss is reported in the log once it is read again | Metric `ironbgpd_log_lines_dropped_total`; `a_log_nobody_reads_stops_neither_keepalives_nor_changes` in `tests/stalled_log_reader.rs`; ADR-094 |
| A stop: `shutdown_deadline` (default 5 s) | A stop never takes longer than the deadline | **Give up and report**: see [chapter 7](07-restart.md), exit status 1 or 3 | ADR-075 |

### Why a full belt does not hang up the phone

The most delicate rail is the first one. A [hold time](../glossary.md#hold-time)
is the number of seconds a session survives without hearing from the peer;
each side sends a KEEPALIVE ("still there?") often enough to stay inside it.
If a full belt stopped the session task altogether, it would stop sending
KEEPALIVEs, and the peer would hang up: a slow daemon would turn into a lost
session and a lost table, a protocol timer broken by a queue.

So the session task never blocks on handing over an event. When the event
belt is full it keeps the event, stops reading the peer and keeps servicing
its timers. A KEEPALIVE it sends produces no event, so nothing is in its way.
TCP's own flow control then slows the peer down. If the consumer never
resumes, the session does not grow a backlog forever: when the hold timer
fires with 64 events held and the peer still talking, it ends the session
with Cease / Out of Resources (RFC 4486), a reset with a known bound, counted
in a metric. The session README has the whole table of
[timer supervision and backpressure](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/README.md#timer-supervision-and-backpressure).

## A worked example: the RTR answer bound (ADR-077)

[RPKI](../glossary.md#rpki) data reaches ironbgpd from a cache server over
[RTR](../glossary.md#rtr) (RFC 8210). A cache sends an answer as a stream of
records, one per [ROA](../glossary.md#roa)-derived entry, and ends it with an
End of Data message. ironbgpd stages the records and publishes them only
when End of Data arrives, so it never validates routes against half an
answer.

(This bound landed in [#487](https://github.com/dbrucknr/ironbgp/pull/487);
a build from before it has no `max_answer_records` setting and rejects the
key.)

**The defect (#413).** The deadlines that bound a silent cache did not bound
a busy one: every record counts as progress. A cache that kept sending
distinct records and never sent End of Data grew the staged set, and the
daemon's memory, without limit.

**The bound.** `RtrConfig::max_answer_records`, set by
`[daemon.rpki] max_answer_records`, default 2,000,000: about 1.9 times the
global RPKI table on the day it was chosen. It counts distinct records
staged, not messages, so a record repeated in an update counts once.

**At the bound** (`fn judge` in
[`crates/ironbgp-rpki/src/client.rs`](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-rpki/src/client.rs)):
the record that would make it one more refuses the whole transfer. The
client sends an Error Report with code 1, "Internal Error" (RFC 8210 §12:
"Errors which are considered fatal MUST cause the session to be dropped"),
drops the session and discards everything staged. The last completed data
stays in use, with **its own** expiry deadline, which the refusal does not
extend. After the Retry Interval the client asks again.

**Why that is correct at any value.** Whether the bound is 1 or a billion,
no partial answer is ever published and no data is used past its expiry.
The value decides only how large an honest answer can be before the cache is
treated as unusable, and how much memory a dishonest one can take. That is
the rule in one sentence: the size affects what ironbgpd can handle,
never what it believes.

**Seeing it coming.** At three quarters of the bound (1,500,000 at the
default, `fn answer_warning_at`), the client logs one WARN for that answer.
The gauges `ironbgpd_rpki_answer_records` and
`ironbgpd_rpki_answer_records_limit` show how close the cache has come,
and `GetRpkiStatus` carries the same two numbers.

The full reasoning, the memory measurements and the tests
(`regression_tests/answer_bound.rs` in `ironbgp-rpki`) are in
[ADR-077](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-077--rtr-a-caches-answer-may-stage-at-most-max_answer_records-records-one-more-refuses-the-transfer).

## A counter-example that was fixed: the replay timeout

Sizes that decide correctness do get written; the rule exists because they
are found. Until
[ADR-062](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-062--end-of-rib-waits-for-completereplay-the-replay-timeout-only-starts-the-sessions),
`replay_timeout` both started the sessions and let End-of-RIB go out. End-of-RIB
makes a Graceful Restart router remove every route still stale, so a timeout
shorter than the controller's replay removed every block not yet replayed.
The timeout had to be "long enough, but not too long": a correctness property
resting on a tuned duration. The fix split the two jobs. The timeout now only
starts the sessions; End-of-RIB waits for `CompleteReplay`, however long that
takes (`startup_gate.rs`).

## Known gaps

Stated plainly, from [the flow model](../how/flow-model.md#lanes-what-is-separated-today-and-what-is-not):

- One shared event channel (256 events) carries every session's control
  events and UPDATEs, so a flood from one peer can delay another's events.
  Its depth is not exported as a metric yet.
- Tearing down a peer that sent N routes withdraws them in one lock hold,
  proportional to N ([#666](https://github.com/dbrucknr/ironbgp/issues/666)).
- Batches are applied in bounded holds but are not atomic: a watcher or a
  peer can see the first part of a batch before the rest (ADR-064).

## Exercises

### 1. Find the numbers

List the named bounds in the code:

```console
$ grep -rn "const HOLD_PREFIXES\|const HOLD_TIME\|pub const MAX_LEN\|const MAX_REQUEST_BYTES\|const CLOSE_FLUSH_TIMEOUT" crates/ --include=*.rs
```

For each of `HOLD_TIME`, `MAX_REQUEST_BYTES` and `MAX_LEN`, predict which of
the three overflow behaviours applies, then check against the table above.
One line of the output is not a BGP or daemon bound at all: which?

<details><summary>Answer</summary>

`HOLD_TIME` (2 ms, `daemon/outbound_queue.rs`): wait, the work stays owed
for the next hold. `MAX_REQUEST_BYTES` (`4 << 20`, 4 MiB, `grpc.rs`): refuse
with `OUT_OF_RANGE` before anything is applied. `MAX_LEN` (4096,
`message/header.rs`): refuse, with a Bad Message Length NOTIFICATION.
`CLOSE_FLUSH_TIMEOUT` is 5 s in `transport/schedule.rs`. The odd one out is
`crates/ironbgp-credentials/src/md5.rs: pub const MAX_LEN: usize = 80`,
the longest TCP MD5 password accepted (Linux's `TCP_MD5SIG_MAXKEYLEN`), a limit on configuration.

</details>

### 2. Does a full belt stop the KEEPALIVEs?

Predict: the daemon stops taking events from one session, so its event belt
fills. Does ironbgpd keep sending KEEPALIVEs to that peer? Read
`keepalives_continue_while_the_event_channel_is_full` in
`crates/ironbgp-session/tests/deadline_supervision.rs`, then run it:

```console
$ CARGO_BUILD_JOBS=4 chrt --idle 0 nice -n 19 cargo test -p ironbgp-session --test deadline_supervision keepalives_continue_while_the_event_channel_is_full
```

<details><summary>Answer</summary>

Yes. The test passes (`1 passed`). The session task holds events instead of
blocking on the full channel and keeps servicing its timers, so KEEPALIVEs
go out and the session stays up. What ends a permanent stall is
`permanent_consumer_stall_ends_in_a_bounded_overload_reset` in the same file:
Cease / Out of Resources once the hold timer fires with the backlog full.

</details>

### 3. Over the prefix limit

A peer is configured with `max_prefixes_v4 = 1000` and no
`max_prefixes_restart`. It sends its 1,001st IPv4 prefix. Predict: what does
ironbgpd send, what happens to the peer's 1,000 routes, and what brings
the session back? Check against the `max_prefixes_restart` documentation in
`crates/ironbgpd/src/config.rs` and `fn apply_update` in
`crates/ironbgpd/src/daemon/route.rs`.

<details><summary>Answer</summary>

A Cease NOTIFICATION, subcode Maximum Number of Prefixes Reached, wrapped in
a Hard Reset if both sides set the RFC 8538 N bit. The connection's routes
are deleted. With no `max_prefixes_restart` the session stays down: it does
not reconnect, and a connection from the peer does not bring it back. It
comes back on `StartPeer`, or a daemon restart (the hold-down is not
persisted, `a_max_prefix_latch_is_cleared_by_a_restart` in
`crates/ironbgpd/tests/restart.rs`). Removing and re-adding the peer also
clears it, but the re-added peer has only the limits the `AddPeer` request
gives until the next restart: `AddPeer` takes nothing from the config file's
entry, so the request has to repeat them.

</details>

### 4. Size the RTR bound

Using ADR-077's numbers: with the default `max_answer_records`, at what
staged count does the warning fire, and which record refuses the transfer?
If a cache's honest full table grew to 2,100,000 records, what would the
daemon validate routes against? Is anything wrong with its validation?

<details><summary>Answer</summary>

The warning fires at 1,500,000 (`2,000,000 - 2,000,000 / 4`, from
`fn answer_warning_at`). The 2,000,001st distinct record refuses the
transfer. With a 2.1M-record table every full answer is refused, so the
daemon keeps validating against its last completed data until that data's
own expiry, and then every route is `NotFound` (origin validation fails
open). Nothing is ever validated against a partial answer. The WARN, the
gauges, `last_error` and the `RpkiCacheDisconnected` health condition say
why; the remedy is to raise `[daemon.rpki] max_answer_records`.

</details>

## You've got it if you can…

- Name the three permitted overflow behaviours and the four forbidden
  outcomes, and give one bound in ironbgpd for each permitted behaviour.
- Explain why a full event belt does not cost the session its KEEPALIVEs,
  and how a stall that never ends is ended.
- Given a pull request that raises a constant, ask the four questions that
  decide whether it is a fix or a moved failure.

## Go deeper

- [The flow model: stages, bounds and backpressure](../how/flow-model.md):
  every belt, its size, its metrics, and how to find a blockage.
- [Supervision, health and shutdown](../how/supervision.md).
- [Restart and persistence](../how/restart.md), for the replay hold.
- [RPKI and origin validation](../bgp/rpki.md).
- [ENGINEERING_PRINCIPLES.md, "Let work flow through bounded stages"](https://github.com/dbrucknr/ironbgp/blob/main/ENGINEERING_PRINCIPLES.md#let-work-flow-through-bounded-stages).
