## 2026-12-23 (ironbgpd, ironbgp-session: a peer can no longer flood the log with refused routes or connections — issue #651)

An UPDATE of 1,000 prefixes with one bad NEXT_HOP wrote 1,000 WARN lines while the routing state
was locked, and a peer that kept connecting beside its session wrote up to three lines each time.
None of it was counted by reason. Only a configured peer could do this: a connection from any
other address was, and is, logged at DEBUG.

- **Refused routes:** one WARN line for the first UPDATE with each `reason`, with the number of
  prefixes, the first 8, and the attribute at fault; then a summary at most once a minute, also
  after the flood has stopped. This covers a bad NEXT_HOP, a missing mandatory attribute, AS 0,
  AS_SET, a confederation AS_PATH from outside, and a BLACKHOLE request without an agreement.
- **Refused connections:** the first five in any hour from each peer in full, the rest in a
  summary ten minutes later (ADR-097's bound). This covers duplicates of an Established session,
  refused collision candidates with their NOTIFICATIONs and Role Mismatch, a missing TCP MD5 key
  on the listener, and connections accepted without TCP MD5.
- **New metrics,** which count every one: `ironbgpd_bgp_routes_refused_total{peer, reason}`,
  `ironbgp_session_connections_refused_total{peer, reason}` and
  `ironbgp_session_unauthenticated_connections_total{peer}`.
- DEBUG has every event. What is done with the routes and connections has not changed.

**If you parse these lines:** `dropping route: ...`, `dropping IPv6 route: ...`, `ignored BLACKHOLE
announcement(s)...` and the per-UPDATE `... treat-as-withdraw` lines are now `refusing announced
routes: ...` on the target `ironbgpd::daemon::refused_routes`, and `peer` has only the address.
