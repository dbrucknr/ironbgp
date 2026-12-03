## 2026-12-03 (pathvectord, pathvector-session: paced outbound delivery; a full queue no longer resets a session — issues #281, #373)

**What was wrong.** Each UPDATE for a peer was built when the change happened
and put on a 256-message channel with `try_send`. If it did not fit, the
daemon reset the session with Cease / Out of Resources. A table dump that
needed more UPDATEs than the channel holds always overflowed: about 220,000
single-attribute routes at 4,096-octet messages, or 257 distinct attribute
sets. The dump started again on every reconnect, so the peer never kept any
route. Separately (#373), the channel was the peer's, not the session's.
UPDATEs queued while the event loop had not yet seen the old session end
were sent on the session that replaced it.

**What it does now.**

- **Queue per session.** Each Established session has its own UPDATE queue,
  created at Established and closed when the session ends. A producer is told
  `Closed`, not `Full`, and nothing queued for one session reaches the next
  (#373).
- **Pending prefixes, not queued messages.** The daemon keeps, per session
  and family, an ordered set of prefixes whose state at the peer may differ
  from the Adj-RIB-Out. Every producer marks prefixes in it: route changes,
  origination and withdrawal, policy changes, the initial dump, deferral
  release, and ROUTE-REFRESH (as a follow-up full pass, RFC 2918 §4).
- **Pump.** The event loop's pump builds UPDATEs from the Adj-RIB-Out at send
  time (RFC 4271 §3.1), so the peer is never sent an older version of a
  route. It sends only as many as the queue has room for. A prefix stays
  pending until its UPDATE is accepted.
- **A full queue waits.** When the queue is full, the event loop waits for
  room. The wait is a future it owns, not a spawned task, so a shutdown
  discards it (ADR-017), and the heartbeat pumps again as a fallback. A full
  queue never ends a session. The RFC 9687 SendHoldTimer remains what closes
  a session to a peer that reads nothing. The Out of Resources path is gone.
- **End-of-RIB.** It is sent once per session and family, the moment every
  prefix of the initial dump has gone, ahead of anything else (RFC 4724 §2,
  §4).
- **Changes during the dump.** A change made while the initial update is
  still going out does not wait for it. While both are pending, every three
  initial-update UPDATEs are followed by one of later changes. A new block or
  unblock after a restart or reset reaches the peer within a few UPDATEs of
  what is already queued, and the dump keeps at least three quarters of the
  room, so a stream of changes cannot hold back End-of-RIB either. A prefix
  that is in the initial update and changes before it is sent goes out once,
  as it is then.
  Each kind of turn rotates between IPv4 and IPv6 on its own, starting with
  the family not served last. So while both families have later changes
  pending they take every other later slot, whichever family is dumping.

The dump still marks the whole table in one pass under the write lock. A
paced walk is later work.

**New metrics:**

- `pathvectord_bgp_outbound_pending_prefixes{peer,afi}`
- `pathvectord_bgp_outbound_oldest_pending_seconds{peer,afi}`
- `pathvectord_bgp_outbound_queue_full_total{peer}`
- `pathvectord_bgp_initial_export_seconds{peer,afi}` (Established to
  End-of-RIB)

**Tests.**

- **Model peer.** A proptest applies random interleavings to a model peer:
  announce, replace, withdraw, room of 0–3 messages, ROUTE-REFRESH, export
  flips and reconnects. At quiescence the peer must hold export(Loc-RIB), with
  End-of-RIB once, the session never closed, and pending work no larger than
  the table. It also checks that End-of-RIB comes after every prefix of the
  initial update and is the next message once they are out, and that no
  prefix is sent more often than it changed. A mutant that sends the route
  as it was when marked fails this test, and so do the earlier orderings: one
  that let later changes starve End-of-RIB, and one that held them back until
  it had gone.
- **Two families.** A second proptest, over random queue sizes and room
  (multiples of the share cycle included), dumps either or both families
  with later changes pending in both. While the dump goes out, neither
  family's later changes may get two later slots in a row while the other's
  wait. A single rotation shared by both kinds of turn fails it.
- **Daemon and loopback peers.** These run the real daemon against
  hand-driven peers over loopback:
  - 300 distinct attribute sets reach a reading peer (this fails on the
    previous code with Cease / Out of Resources);
  - a slow reader;
  - churn during the dump, including a withdrawal of a prefix not yet sent;
  - a change made during a long dump, which reaches the peer before the dump
    ends;
  - ROUTE-REFRESH during the dump;
  - a stuck peer closed by the SendHoldTimer while a healthy peer is
    unaffected;
  - no gap reaching the hold time during a long dump;
  - a reconnect during the dump;
  - stopping the event loop with work owed.
- **Changed tests.** #374's isolation tests are no longer ignored. The
  stalled-peer tests now check that the change arrives on the same session
  once there is room, not that the session is reset.
