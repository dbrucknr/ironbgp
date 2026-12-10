## 2026-12-10 (ironbgpd: a `WatchRoutes` subscriber converges at any rate of change — ADR-083, #462)

`WatchRoutes` subscribed to a 1,024-event broadcast, built its whole snapshot in memory,
then streamed it at the client's pace. More than 1,024 changes before the client caught
up ended the stream with `DATA_LOSS`, so under sustained churn a watcher reconnected,
rebuilt a whole-table snapshot, and fell behind again, never converging.

Now each subscriber is owed prefixes, not events, as the outbound queue owes a peer: every
Loc-RIB change marks its prefixes once each, and the stream sends each as the table has it
when it gets there. The snapshot is a walk with a cursor, sent a chunk at a time, not a
copy. A slow client is never cut off and slows no one else; its memory is at most twice
the largest the table has been, whatever the churn. Deltas are now coalesced to the latest
state per prefix, and a prefix that came and went unseen is not reported; the messages are
unchanged (ADR-083 lists what a client may assume). New metrics:
`ironbgpd_watch_routes_pending_prefixes`, and `ironbgpd_watch_lagged_total{stream="peers"}`
for `WatchPeers`, which keeps its 1,024-event buffer. Tests in `grpc_watch_tests.rs` drive
eight times the old buffer during a snapshot and 40,000 changes against a slow reader, and
fail on the previous code with `DATA_LOSS`; four negative controls.
