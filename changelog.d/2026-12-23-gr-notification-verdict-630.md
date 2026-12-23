## 2026-12-23 (ironbgpd tests: the Restart Time check no longer depends on the reader getting CPU — issue #630)

`tests/gr_notification.rs` showed that a route was kept until the Restart Time by a management-API
read that had to start within the last 250 ms of it. On a loaded machine the reader could get no CPU
in that window, and the test then failed on a correct daemon. The tests that a route is flushed at
once had the same weakness: a read had to finish within the Restart Time.

The verdict now comes from the daemon's own log. The `GR restart window expired` line says when the
flush began and, new in this change, how many routes the Loc-RIB still held from the peer
(`routes_ipv4`, `routes_ipv6`): one route held, no earlier than the Restart Time, is what the test
has to show. For a flush it is the `session down` line, written once the routes are withdrawn, within
a Restart Time of the `NOTIFICATION received` line. The
Loc-RIB is still read throughout, and a read that finds the route gone too early, or still there too
late, fails the test. No timeout or tolerance changed.

Two tests hold the reader off until after the Restart Time and must reach the same verdict. Negative
controls: a window one second short, one four seconds long, a route that leaves the Loc-RIB before the
window ends, and a Cease without the "N" bit that retains the route each fail the tests, with the
reader running and held off.
