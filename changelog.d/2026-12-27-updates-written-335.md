## 2026-12-27 (ironbgp-session: how many UPDATEs were written to the peer — issue #335, step 3)

A BMP station's Adj-RIB-Out view "MUST convey ... what is actually transmitted to the peer" (RFC 8671
§5.1). All the daemon could tell was what the session's queue had accepted, and what is queued when a
session ends is never written. Each Established session now has a count of the UPDATEs whose last octet
its connection has taken, End-of-RIB included (ADR-121, decision 4). Nothing reads it yet.

The session writes UPDATEs in the order the queue accepted them, one message for each, so a count of
`n` means the first `n` accepted. A reader is woken at most once until it has read the count, and the
session never waits for one.

- **Changed API**: `SessionInfo::updates` is now a `SessionUpdates`: the queue as before (`sender`)
  and the count (`written`, an `UpdatesWritten`).
- The tests give the session a connection that takes an exact number of octets, then blocks or fails.
  They compare the count with the whole UPDATEs in the octets it took, after every octet of a mix of
  messages, across failures, and across two sessions.
