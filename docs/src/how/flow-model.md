# The flow model: stages, bounds and backpressure

> **You'll need to know:** [How ironbgp works](index.md), and the terms
> [session](../glossary.md#session), [UPDATE](../glossary.md#update),
> [Adj-RIB-Out](../glossary.md#adj-rib-out), [KEEPALIVE](../glossary.md#keepalive)
> and [controller](../glossary.md#controller).

**In short.** Work moves through ironbgpd like water through pipes. Each
stage takes work from a bounded queue in front of it and hands it on to the next.
When a stage downstream is slow, the stage in front of it waits, and the wait
travels back towards the source. Nothing in between grows without bound. A
pipeline's throughput is that of its narrowest stage, and the aim is for that
stage to be the peer and the wire, not something inside the daemon. This page
names every stage, its bound, what happens when the bound is reached, and the
metrics that show its rate and its backlog. It describes the code as it is,
gaps included. The rule behind it is the "Let work flow through bounded stages"
principle in
[ENGINEERING_PRINCIPLES.md](https://github.com/dbrucknr/ironbgp/blob/main/ENGINEERING_PRINCIPLES.md#let-work-flow-through-bounded-stages).

## The pipes

Work flows down the arrows. Backpressure runs up them. Numbers in brackets are
capacities.

```text
        INBOUND                                        MANAGEMENT
  peer router                                     controller (gRPC client)
      │ TCP: kernel receive buffer                     │ request
      ▼                                                ▼
  session task, one per peer ◀─ commands [8]      decode, at most 4 MiB
      │ decoded messages become events                 │
      ▼                                                │
  per-session event channel [64]                       │
    + events held while it is full [64]                │
      │                                                │
      ▼                                                │
  forwarder, one per peer                              │
      │                                                │
      ▼                                                ▼
  shared event channel [256] ─▶ event loop ─▶ ┌──────────────────────────┐
                                (batches)     │ state lock: RIBs and the │
                                              │ outbound queues          │
                                              └─────┬──────────┬─────────┘
                                                    │          │ WATCH
                                         OUTBOUND   │          ▼
                                                    │   per watcher: prefixes owed,
                                                    │   once each (peers: broadcast
                                                    │   [1024 signals])
                                                    │          ▼
                                                    │   WatchRoutes / WatchPeers
                                                    │   stream ─▶ gRPC client
                                                    ▼
                         outbound queue, per peer and address family:
                         later changes │ walked prefixes, one entry per prefix
                                                    │
                                                    │ pump: at most 2 ms or
                                                    │ 4,096 prefixes per lock hold
                                                    ▼
                         per-peer UPDATE channel [16]
                                                    │
                                                    ▼
                         session task writer (8 KiB batches)
                                                    │
                                                    ▼
                         kernel send buffer (about 64 KiB not yet sent)
                                                    │ TCP
                                                    ▼
                         peer router: reads, selects, installs
```

The session task appears twice: the same task reads the peer (inbound) and
writes to it (outbound). `AddPeer`, `RemovePeer` and `CompleteReplay` do not
take the lock directly from gRPC; they go to the daemon's command processor
through a channel of 32, and the RPC waits while it is full. `AddPeer` and
`CompleteReplay` also wait for their result; nothing they wait for is under a
peer's control.

This page does not yet cover the kernel FIB writer or its feed of kernel route
notifications, which branch off the routing state.

## Stage by stage

"Rate" and "backlog" name the Prometheus metrics that show how fast a stage
moves work and how much is waiting in front of it
([metrics reference](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgpd/README.md#metrics-reference),
[session metrics](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/README.md#metrics)).
"Measured" is a number from a recorded run, where one exists. Every such
number is end to end, through several stages; no stage has been measured on
its own yet.

| Stage (code) | Bound | At the bound | Rate | Backlog | Measured | Known gaps |
|---|---|---|---|---|---|---|
| Peer's TCP connection, inbound (kernel) | The kernel's receive buffer | The session stops reading, so TCP flow control slows the peer | `ironbgpd_bgp_updates_received_total{peer}` | None in the daemon (the socket's `Recv-Q`, from `ss`) | See the event loop row | |
| Session task, reading (`crates/ironbgp-session/src/transport/mod.rs`, `outbox.rs`) | Per-session event channel of 64; while it is full, further events are held, up to 64 (`EventBacklogLimit`) | Wait: holds events in order and stops reading the peer; timers keep running. If the consumer never resumes, the session is reset with Cease / Out of Resources | `ironbgpd_bgp_updates_received_total{peer}` | `ironbgp_session_event_send_blocked_seconds{peer}` (how long each blocked spell lasted); `ironbgp_session_event_backlog_resets_total{peer}` | Unmeasured | |
| Session commands (`transport/mod.rs`, `daemon/session_queue.rs`) | Channel of 8, polled first whenever the task waits | No task that serves other peers waits: a command waits in its place in line in a task of its own, an inbound connection is closed, and `StartPeer` and `SoftReset` are refused as busy | None | `ironbgpd_session_command_queue_full_total{peer}`, `ironbgpd_bgp_inbound_connections_dropped_total{peer}` | Unmeasured | A replacement session's `Start` relies on the channel holding at least two commands, with no assertion (TODO) |
| Forwarder (`crates/ironbgpd/src/daemon/event_loop/forward.rs`) | None of its own: one event in hand | Wait for room in the shared channel | None | None | Unmeasured | |
| Shared event channel (`daemon/bootstrap.rs`) | 256 events from all sessions, of every kind, in one queue | Wait: the forwarders wait, then each session's own channel fills (row above) | None | None yet: its depth is not exported ([#667](https://github.com/dbrucknr/ironbgp/issues/667)) | Unmeasured | One lane for control events and bulk UPDATEs |
| Event loop and state lock (`daemon/event_loop/mod.rs`, `batch.rs`) | A batch stops taking more events after 10 ms under the lock (`MAX_BATCH_HOLD`); the lock is fair (first come, first served) | Wait: events stay queued in order for the next batch; a management batch takes turns with other writers, one hold of at most 4,096 entries or 2 ms at a time ([ADR-064](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-064--a-management-batch-is-applied-in-bounded-holds-in-request-order-and-is-not-atomic)) | `ironbgpd_event_loop_batch_events` | `ironbgpd_state_lock_wait_seconds{kind}`, `ironbgpd_state_lock_hold_seconds{kind}` (`kind="event_batch"`; a management batch's holds are `grpc_originate_batch`, `grpc_withdraw_batch` and `grpc_originate_batch_check`) | One peer's full table, 1,097,777 prefixes, in 1.28 s median (2026-12-11), from the first UPDATE written until the daemon's table holds the last one ([head-to-head](../gen/results/headtohead.md)) | A batch's first event runs to completion. Each kind is bounded by the event (an UPDATE by its size, an Established or ROUTE-REFRESH by one pump's budget) except a session's end: the teardown of a peer that sent N routes withdraws them in one hold, O(N) ([#666](https://github.com/dbrucknr/ironbgp/issues/666)); one that sent nothing costs the same at any table size. The flush pumps every session within one hold's budget between them ([ADR-071](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-071--tables-of-the-tables-size-grow-a-segment-at-a-time-a-teardown-looks-only-where-the-peers-routes-are-a-flush-pumps-for-one-budget)) |
| Management API (`crates/ironbgpd/src/grpc.rs`) | At most 64 connections (`max_connections`) and 32 starting; 4 batches, 8 urgent batches of at most 1,024 entries and 64 single changes of each kind, 48 reads and 8 `WatchRoutes` in progress; requests of at most 4 MiB encoded (`MAX_REQUEST_BYTES`, every RPC); `ListOriginatedRoutes` pages of 3 MiB; whole-table listings read 2,048 entries per read-lock hold | Close a connection past the cap; refuse a request past its kind's limit with `ABORTED`, before its message is read ([ADR-096](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-096--management-connections-and-requests-are-bounded-each-in-pools-that-cannot-starve-bgp-or-a-withdrawal)). Refuse an oversized request with `OUT_OF_RANGE` before the method runs, so nothing is applied; other RPCs wait for the lock. An RPC that changes state answers in a few bytes whatever its request or the number of peers (`OriginateRoute`: one next hop per peer), so an accepted request is always answered within a client's default 4 MiB ([ADR-061](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-061--a-request-that-changes-state-is-answered-within-the-limit-it-was-sent-under)). A batch (`OriginateRoutes`, `WithdrawOriginatedRoutes`) is checked whole, then applied in request order in holds of at most 4,096 entries or 2 ms, so a single change waits for one hold of it, not for all of it; a batch is not atomic to readers, and one stopped by a shutdown fails with `UNAVAILABLE` naming how many of its first entries were applied. A refusal's message is at most 1 KiB (a count of the problems and the first that fit), so it fits in the trailer that carries it under any common client's header limit. Parsing and the duplicate check run on the blocking pool, not on an async worker ([ADR-064](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-064--a-management-batch-is-applied-in-bounded-holds-in-request-order-and-is-not-atomic)) | None per RPC | `ironbgpd_management_connections`, `ironbgpd_management_connections_refused_total{reason}`, `ironbgpd_management_requests_refused_total{kind}`; `ironbgpd_grpc_requests_too_large_total{method}`; `ironbgpd_state_lock_wait_seconds{kind="grpc_*"}`; `ironbgpd_state_lock_hold_seconds{kind="grpc_originate_batch"}` (one sample per hold) | 3M IPv4 routes originated in 4.68 s median, 10,000 per call ([2026-12-04](../gen/results/2026-12-04-capacity-ipv4-ipv6.md)). During a batch of the largest size (144,277 routes), a single change took at most 13.9–15.9 ms in three runs, against 147 ms with the batch in one hold (release build, loopback, ADR-064) | Tables of the table's size grow a segment at a time, so no hold moves more than one segment of any of them, whatever the size of the table ([ADR-071](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-071--tables-of-the-tables-size-grow-a-segment-at-a-time-a-teardown-looks-only-where-the-peers-routes-are-a-flush-pumps-for-one-budget)). Parsing and checking a batch run on the blocking pool, but tonic decodes the request message on an async worker first: in a debug build on a loaded 2-CPU host, decoding a 4 MiB request once held up a single change on the same worker for 318 ms (ADR-064); `ListRoutes` pages by count, and page size 0 returns the whole table ([#115](https://github.com/dbrucknr/ironbgp/issues/115)) |
| Outbound queue (`daemon/outbound_queue.rs`) | One entry per prefix, so never more than the table plus what the peer holds; a walk holds a cursor, not a copy | Nothing to overflow: a prefix changed again before it is sent is still one entry, sent as it then is | `ironbgpd_bgp_updates_sent_total{peer}` | `ironbgpd_bgp_outbound_pending_prefixes{peer,afi}`, `ironbgpd_bgp_outbound_oldest_pending_seconds{peer,afi}`, `..._walk_prefixes_remaining{peer,afi}` | See the writer row | |
| Pump (`daemon/pump.rs`) | At most 2 ms or 4,096 prefixes per lock hold; urgent changes get three UPDATEs in every four while anything else is pending ([ADR-122](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-122--urgent-changes-are-a-class-the-caller-asks-for-with-three-quarters-of-a-session-while-they-last)), and of the rest later changes get one in every four while a walk runs | Wait: when the UPDATE channel is full, the prefix stays owed, and the pump resumes once 64 slots, or half the channel if that is fewer, are free | `ironbgpd_bgp_updates_sent_total{peer}` | `ironbgpd_bgp_outbound_queue_full_total{peer}`; `ironbgpd_state_lock_hold_seconds{kind="outbound_pump"}` | A first send of 3M IPv4 routes to one BIRD receiver: the pump held the lock 2.68–3.58 s of the 2.81–3.82 s from Established until the receiver held them all, 94–96 % of the time, so the pump was the narrow stage. Its holds: p99 in the ≤ 3 ms bucket, longest in the ≤ 3 ms bucket in 2 runs and ≤ 7.5 ms in 1 ([measured](#measured-2026-12-06)). With walk UPDATEs filled before they go and every kind of work paced ([ADR-068](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-068--a-pump-hold-ends-within-its-time-at-every-reading-of-the-clock-a-walk-update-goes-out-full-unless-that-would-delay-it)), 1M and 3M IPv4 routes to 1 or 8 loopback receivers go in 812–813 prefixes per UPDATE (623–678 before), 17–20 % fewer UPDATEs, 38 % fewer with changes during the send; pump hold p99 1.99–2.02 ms (2.06–2.15 before), 0.01–0.05 % of holds past 2.05 ms (1.8–5.1 % before) | A hold can still pass 2 ms, by up to 0.35 ms: the measured cases were page faults on first writes to the Adj-RIB-Out, interrupts, or the thread descheduled, none bounded by the pump. At 3M routes to 8 receivers the send takes 1.5–6 % longer than before ADR-068; at 1M routes or one receiver, no longer (ADR-068, Measured) |
| Per-peer UPDATE channel (`UPDATE_CHANNEL`, `transport/mod.rs`) | 16 UPDATEs: about 64 KiB at 4,096 octets each, but up to 1 MiB to a peer with Extended Messages ([#786](https://github.com/dbrucknr/ironbgp/issues/786)) | Wait (the pump row) | None | None | Unmeasured | One FIFO: a change waits behind the UPDATEs already in it ([ADR-022](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#amendment-2026-12-04-what-may-wait-ahead-of-a-change-outside-the-daemon)) |
| Session task, writing, and kernel send buffer (`transport/schedule.rs`, `transport/link.rs`) | 8 KiB encoded per write batch; the kernel takes no more once it holds 64 KiB unsent (`TCP_NOTSENT_LOWAT`, Linux), which the last write can pass: up to 113 KB seen in [Lab 4](../learn/labs/04-back-pressure.md) | Wait for the peer to read. A peer whose TCP acknowledges no whole message for the SendHoldTime (at least 8 minutes, RFC 9687) is disconnected within 9/8 of it; on Linux a KEEPALIVE that only reached the local socket does not count ([ADR-067](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-067--a-message-is-sent-for-the-sendholdtimer-when-the-peers-tcp-has-acknowledged-it)) | `ironbgpd_bgp_updates_sent_total{peer}` | None in the daemon (the socket's `Send-Q` and unsent bytes, from `ss`); `ironbgp_session_send_hold_expired_total{peer}` | 3M IPv4 routes, Established to End-of-RIB on the wire: 2.86 s median. A block reached the wire in 286 ms p99 during a full 3M send, and in 0.53 ms p99 in steady state at 1M | |
| Peer router | Its own receive buffer and processing | Its TCP window closes, and the wait comes back up this chain | Outside the daemon | Outside the daemon | Re-sending 3M routes to one BIRD receiver that has cleared its table takes 3.06–3.37 s with about 8 changes made during each re-send, about as long as a first send. With the capacity harness's default change load (about 60 block and unblock calls a second, 16 in flight, each polled on BIRD's CLI every millisecond until seen) it takes 11.6–12.5 s, and the pump holds the lock only 28–29 % of that time: the receiver is the narrow stage, busy with the harness's extra work. The 11.3–11.8 s in [ADR-022's amendment](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#amendment-2026-12-04-what-may-wait-ahead-of-a-change-outside-the-daemon) were measured that way ([measured](#measured-2026-12-06)) | |
| Route watchers (`daemon/route_watch.rs`, `grpc.rs`) | Per subscriber, one entry per prefix owed and per prefix its client holds: never more than twice the largest the table has been; the snapshot is a walk with a cursor, not a copy | Nothing to overflow: a prefix changed again before it is sent is still one entry, sent as it then is. A slow client slows only itself and catches up (ADR-083) | None | `ironbgpd_watch_routes_pending_prefixes` | See ADR-083 | |
| Peer watchers (`daemon/state.rs`, `grpc.rs`) | Broadcast of 1,024 signals; per subscriber, the last state it was sent of each peer | Nothing to overflow: one read of the peers answers every signal waiting, and a subscriber is sent the peers that differ. It never slows the daemon | None | None | Unmeasured | |
| Log lines (`log_queue.rs`) | 4 MiB waiting, and as much in the write under way | Drop the new line, count it, and report the loss once the log is read again; DEBUG and INFO give way first, ERROR last. The per-route lines of a batch wait for a reader that is reading (ADR-094) | `ironbgpd_log_lines_dropped_total{reason}` (lines lost) | `ironbgpd_log_queue_bytes` | Unmeasured | |

The 2026-12-04 figures are from one host, on loopback, with one receiver;
their run context is on the [results page](../gen/results/2026-12-04-capacity-ipv4-ipv6.md).
The UPDATE channel and the kernel's unsent limit were sized by measurement:
[ADR-022's amendment](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#amendment-2026-12-04-what-may-wait-ahead-of-a-change-outside-the-daemon)
records how a change's delay to the wire changed with them.

### Measured 2026-12-06

The pump and peer router figures above. One x86-64 host with 32 threads,
loopback, one BIRD 3.4.1 receiver, 3 runs of each command, each under the
shared benchmark lock. The daemon was a release build of `main` at `b3b991a`
with temporary timing of each lock hold added, written to a file off the lock;
its send rate matched the unmodified build's within 1 %:

```bash
# Default change load during each re-send.
capacity --daemons ironbgpd --scales 3000000 --receivers 1 --runs 1 \
  --phases advertise,change-during-dump,reset --change-dumps 2 --timeout-secs 900
# The same re-sends with few changes: one a second, one in flight, at most 5.
capacity --daemons ironbgpd --scales 3000000 --receivers 1 --runs 1 \
  --phases advertise,change-during-dump --change-dumps 2 --change-interval-ms 1000 \
  --change-concurrency 1 --change-max 5 --change-after 2 --teardown-changes 0 \
  --timeout-secs 300
```

| | Default change load | Few changes |
|---|---|---|
| First send, Established until the receiver holds 3M | 2.81, 2.82, 3.82 s | 3.02, 3.02, 2.82 s |
| Its `outbound_pump` lock hold, summed | 2.70, 2.68, 3.58 s | 2.74, 2.69, 2.68 s |
| Re-sends (`change.dumpN.r0.daemon_dump_secs`) | 11.82, 11.98; 12.27, 11.56; 12.45, 12.03 s | 3.21, 3.37; 3.06, 3.15; 3.26, 3.12 s |
| Changes made during the re-sends | 757, 725, 739 | 16, 15, 16 |
| `outbound_pump` hold over the `change-during-dump` window | 6.66, 6.82, 7.11 s | 6.07, 5.74, 5.79 s |
| Reset (`reset` phase) | 2.81, 3.02, 3.02 s | not run |

The `change-during-dump` window also covers each teardown, so the pump's
share of the re-sends is a little below hold ÷ re-send time: about 28–29 %
with the default load and 91–92 % with few changes. Each re-send goes to a
receiver that has cleared its table (the phase waits for it to be empty). The
daemon's own cost of the changes is small: the extra UPDATEs and lock holds
they cause are already counted in the pump's hold, which barely grows. What
grows is the receiver's work: BIRD's CPU, read from `/proc` beside the runs,
reached 1.3 cores with the default load and
about 1 core with few changes. How much of that is the CLI polling, and how
much the changes and the extra UPDATEs that carry them, was not separated.

Two bounds outside this chain used to break the same rule. Neither is open now:

- `OriginateRoutes`: a single block waited behind the whole of a large batch
  ([#281](https://github.com/dbrucknr/ironbgp/issues/281)). A batch is now
  applied in holds of at most 4,096 entries or 2 ms, so a single change waits
  for one hold, not for the batch
  ([ADR-064](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-064--a-management-batch-is-applied-in-bounded-holds-in-request-order-and-is-not-atomic)).
- `replay_timeout`: a replay slower than it got End-of-RIB after a partial
  table, and a Graceful Restart peer then removed every block not yet replayed
  ([#282](https://github.com/dbrucknr/ironbgp/issues/282)). Now the timeout
  only starts the sessions; End-of-RIB waits for `CompleteReplay` however long
  the replay takes
  ([ADR-062](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md)),
  and the wait shows in `ironbgpd_replay_incomplete` and
  `ironbgpd_replay_incomplete_seconds`. `ironbgpd_replay_timeouts_total`
  counts the timeouts.

What still lets one piece of work wait behind another is in the table's last
column: tonic decodes a management request on an async worker before the
daemon sees it, so a 4 MiB request can hold up a single change on the same
worker (318 ms once, in a debug build on a loaded host); and an event batch's
first event runs to completion, which for the teardown of a peer that sent N
routes is O(N) ([#666](https://github.com/dbrucknr/ironbgp/issues/666)).

## Backpressure that keeps the session alive

A full event channel does not stop KEEPALIVEs. The session task never waits to
hand over an event: when the channel is full it holds the event and stops
reading the peer, and it keeps servicing its timers. A KEEPALIVE it sends
produces no event, so nothing stands in its way. A peer that falls silent is
still timed out, because the HoldTimer keeps running. If the consumer never
resumes, the session ends in a bounded reset rather than growing its backlog.
The tests are in `crates/ironbgp-session/tests/deadline_supervision.rs`:
`keepalives_continue_while_the_event_channel_is_full`,
`consumer_stall_longer_than_hold_time_keeps_a_talking_peer`,
`silent_peer_is_timed_out_while_the_event_channel_is_full` and
`permanent_consumer_stall_ends_in_a_bounded_overload_reset`. The session's
README has the whole table of
[timer supervision and backpressure](https://github.com/dbrucknr/ironbgp/blob/main/crates/ironbgp-session/README.md#timer-supervision-and-backpressure).

## Lanes: what is separated today, and what is not

Work of different urgency should not wait in one queue. Today:

- **Separated.** Inside a session task, commands are served first and timers
  take turns with input, so a flood of UPDATEs cannot delay a KEEPALIVE or a
  stop. In the outbound queue, later changes and a table walk are separate
  sets: while both are pending, one UPDATE in four carries later changes, so a
  route made during a full send does not wait for the whole send
  ([ADR-022](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-022--whole-table-outbound-work-is-a-paced-walk-in-prefix-order-with-bounded-lock-holds)).
  A large `OriginateRoutes` or `WithdrawOriginatedRoutes` batch is applied in
  holds of at most 4,096 entries or 2 ms, and the lock is first come, first
  served, so a single change made meanwhile waits for one hold of the batch,
  not for the batch
  ([ADR-064](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-064--a-management-batch-is-applied-in-bounded-holds-in-request-order-and-is-not-atomic)).
  That is turn-taking on one lock, not a priority lane: a single change still
  waits for the hold under way, whatever its kind. Once applied, a single
  change (`OriginateRoute`, `WithdrawOriginatedRoute`) goes ahead of the later
  changes a session still owes, so it does not wait behind a batch's backlog
  for a peer that reads slower than the batch was applied
  ([ADR-082](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-082--a-single-change-goes-ahead-of-the-later-changes-a-session-still-owes)).
  What a controller asks for as urgent (`OriginateUrgentRoutes`,
  `WithdrawUrgentRoutes`) is a class of its own at each peer: 3 UPDATEs of it, then
  1 of everything else, while both are pending
  ([ADR-122](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-122--urgent-changes-are-a-class-the-caller-asks-for-with-three-quarters-of-a-session-while-they-last)).
  One change does wait for others, at that peer: a withdrawal goes after the
  overlapping routes that took over before it was made, and brings them
  forward with it, so that no address is uncovered on the way
  ([ADR-101](https://github.com/dbrucknr/ironbgp/blob/main/DECISIONS.md#adr-101--overlapping-routes-an-address-stays-covered-while-one-route-replaces-another)).
- **Not separated.** The shared event channel carries every session's control
  events and UPDATEs in one queue. A management write waits for the lock
  behind whatever holds it (the event loop row says which holds are not yet
  bounded). The per-peer
  UPDATE channel and the kernel buffer are first in, first out. A priority lane
  for live changes there was considered and not taken, because it would need
  to track what is in flight to keep each prefix's changes in order (ADR-022's
  amendment). The lane of ADR-082 is in the daemon's pending set instead,
  which holds prefixes, not versions of them, so a single change still waits
  for those two (16 UPDATEs, and about 64 KiB in the kernel) and for the peer's own
  receive buffer. The 16 are counted in messages, not octets, so with
  Extended Messages (RFC 8654) they hold more: about 330 KB during a dump of
  IPv4 /32s.

## How to find a blockage

Start from the symptom and walk up the pipes until a stage's backlog stops
growing; the stage below that one is the narrow one.

- **One route has not reached a peer.** Ask `GetExportStatus` for that peer
  and prefix: it names the stage the prefix waits in (MRAI, the coalescing
  buffer, the outbound queue, a table walk), or why it will not be sent at
  all. It reads the same structures the pump sends from, so it cannot
  disagree with them. `SENT` is the handoff to the session; past that, look
  at the socket and the router.
- **Routes reach a peer late.** Look at
  `ironbgpd_bgp_outbound_oldest_pending_seconds{peer}`.
  - If it grows and `ironbgpd_bgp_outbound_queue_full_total{peer}` grows
    too, the pump is waiting for room: the session, the socket or the peer is
    the narrow stage. Check the socket's unsent bytes with `ss -tmi`. Usually
    the peer is reading slowly, which is the narrowest stage working as
    designed. `ironbgp_session_send_hold_expired_total` rising means a peer
    stopped reading entirely.
  - If it grows while `queue_full_total` does not, the pump is not getting
    turns at the lock. Compare `ironbgpd_state_lock_wait_seconds{kind="outbound_pump"}`
    with `ironbgpd_state_lock_hold_seconds` by `kind` to see what holds
    the lock.
- **Routes from a peer are taken in slowly.** Samples of
  `ironbgp_session_event_send_blocked_seconds{peer}` mean that the session
  had to stop reading because the event loop was behind. Look at
  `ironbgpd_state_lock_hold_seconds{kind="event_batch"}` and
  `ironbgpd_event_loop_batch_events`. The shared channel's depth is not
  exported yet. `ironbgp_session_event_backlog_resets_total` rising means
  the loop stopped taking events altogether.
- **KEEPALIVEs are late.** `ironbgp_session_keepalive_lateness_seconds{peer}`
  measures the session task's own scheduling, not the channels: look for CPU
  starvation.
- **A management call is slow.** `ironbgpd_state_lock_wait_seconds{kind="grpc_*"}`
  shows the wait for the lock; the `kind` of the long holds shows what was
  ahead of it.
- **A watcher is behind.** Neither watch stream ends for it: a slow client is sent
  each prefix or peer as it is when it reads. For routes,
  `ironbgpd_watch_routes_pending_prefixes` shows how far behind.

The soak's dashboard (`just lab-soak-dashboard`) puts these metrics on one
timeline with the socket queues. It also draws this page's chain live, as
[the flow diagram](https://github.com/dbrucknr/ironbgp/blob/main/lab/soak/FLOW-DIAGRAM.md).
Each stage is coloured by how much of the last 5 s it spent at its bound,
and each arrow shows its rate. That page maps every box and arrow to its
metric and query, and lists the stages that have no metric yet.
