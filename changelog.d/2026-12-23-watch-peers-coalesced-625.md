## 2026-12-23 (ironbgpd: `WatchPeers` sends what changed, and no longer cuts a reader off — issue #625)

Every route change signalled every `WatchPeers` subscriber, which then re-read
and re-sent every peer. A few thousand changes put a subscriber over 1,024
signals behind, and its stream ended with `DATA_LOSS` although no session had
changed. A subscriber now reads the peers once for all the signals waiting, and
is sent only the peers that differ from what it was last sent. It never ends
for falling behind.

**Behaviour changes.** A `CHANGED` event no longer comes for peers that did not
change, so `uptime_seconds` in an old event is not refreshed by other peers'
changes. The metric `ironbgpd_watch_lagged_total` is removed: nothing counts
toward it any more.
