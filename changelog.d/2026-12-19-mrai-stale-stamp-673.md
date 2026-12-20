## 2026-12-19 (ironbgpd: `advertisement_interval` no longer delays a route to a peer that holds none — issue #673)

Only with `advertisement_interval` set (no peer has one by default). After a
peer was sent a route, the next announcement of the prefix within the interval
is held back. A withdrawal is meant to end that, but four paths withdrew a
route without doing so: the loss of the session it came from, stale routes
pruned after a Graceful Restart, the re-evaluation after export policy or VRPs
changed, and a route too large for an UPDATE. The prefix then stayed
unannounced until the interval ended, up to 600 s.

RFC 4271 §9.2.1.1 separates "two UPDATE messages sent". The gate now holds
back only a change to a route in the peer's Adj-RIB-Out, so no path can leave
an interval behind. A change held behind a route that proves too large is
released at once.

Tests cover each path in both families, and each has a control that fails with
the old behaviour (`Mutant::MraiTrustsStamp`,
`Mutant::MraiHoldOutlivesWithheld`).
