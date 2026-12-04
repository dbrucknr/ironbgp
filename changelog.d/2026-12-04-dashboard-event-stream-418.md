## 2026-12-04 (pathvector: the dashboard exits on `q` and redraws at most 30 times a second — issue #418)

After `q` the dashboard restored the terminal but the process ran on until a
key and Enter were typed. The keyboard was read on a `spawn_blocking` thread
that stopped only when it failed to pass on a key, and the Tokio runtime's
shutdown waits for blocking threads. The keyboard is now crossterm's
`EventStream`, dropped before the terminal is restored, so nothing is left for
shutdown to wait on. Keys, peers and routes are all streams awaited in one
`select!`.

The dashboard also redrew after every event and found each route by scanning
a list, so a full table load cost a redraw and a scan per route. Events are
now applied as they arrive and the screen is redrawn at most once every 33 ms,
only after a change: an idle dashboard does not wake, and the first change
after an idle spell is drawn at once. Routes are kept in a map keyed by
prefix, listed IPv4 before IPv6, each by numeric address and then length, and
only the rows that fit are built.

`pathvector-client`'s `test-util` feature gains `test_server`, a management
server whose watch streams stay open and empty.

Tests: an integration test runs the dashboard in a pseudo-terminal against
that server, presses `q` and requires the process to exit within 5 s; with
the keyboard thread from before the fix it is still running after 5 s. Unit
tests cover the keys (`q`, Ctrl-C, other keys, resize, the keyboard ending
or failing), route order, and the redraw schedule under paused time: a burst
of 1000 routes, an idle dashboard, and a change after idle. Negative controls:
drawing on every change fails the burst test; awaiting the frame timer with
nothing to draw fails the idle tests; ordering routes by text fails the order
test.
