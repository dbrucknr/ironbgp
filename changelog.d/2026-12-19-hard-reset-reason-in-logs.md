## 2026-12-19 (ironbgpd: the log names the reason a Hard Reset carries)

With Graceful Restart on, a peer may send the Cease that ends a session inside a
Hard Reset (RFC 8538 §3.1). The log then said only `Cease/Hard Reset`, so an
operator whose router had reached its maximum-prefix limit, and dropped every
route, was not told why. The route-limit lab runs (#287) found it at FRR and
Juniper vJunos-router.

`NOTIFICATION received` and `session down` now name both:
`Cease/Hard Reset (Cease/Maximum Number of Prefixes Reached)`. A new field,
`prefix_limit`, gives the address family and limit if the peer stated them (RFC
4486 §4). `error_code` and `error_subcode` are still those on the wire. A Hard
Reset that carries nothing readable is logged as `(no reason given)`.

`ironbgp-session` gains `NotificationMessage::encapsulated`, `names` and
`prefix_limit`.
