## 2026-12-01 (pathvectord: build route events only when someone is watching)

Every Loc-RIB change converted the new best route to its protobuf form and
sent it on the `watch_routes` broadcast channel, under the state write lock,
whether or not any client was subscribed. With no subscriber each conversion
was discarded. On a full-table replay (`just mrt`, 1.13M prefixes, one peer)
that was about 16% of the daemon's CPU: processing time fell from 2.45 s to
2.06 s, daemon CPU from 2.52 s to 2.13 s (3 runs each, i9-13900K).

`emit_route_events` now returns early when the channel has no receivers.
`watch_routes` subscribes under the state lock, and events are emitted under
the write lock, so a subscriber cannot appear between the check and the send.
