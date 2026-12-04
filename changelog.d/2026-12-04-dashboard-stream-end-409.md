## 2026-12-04 (pathvector: the dashboard stops showing Live when a watch stream ends — issue #409)

When the `WatchPeers` or `WatchRoutes` stream ended without an error, the
dashboard's event loop ignored the end and the status bar kept showing
"● Live", although that pane no longer updated. The loop now records each
stream's end and stops polling it. The status bar shows which stream ended
("○ peer stream ended", "○ route stream ended", or both), and an error still
takes precedence over the end. The keyboard keeps working, so `q` still quits.

The event loop's step is now a function generic over its streams, so tests
drive it without a daemon. Five tests end the streams cleanly, after events or
after an error, and check the status and the quit key. A snapshot covers the
new status bar. Negative controls: ignoring a stream's end (the behaviour before
the fix) fails all five loop tests, and rendering the status bar without the
ended streams fails the snapshot.
