## 2026-12-19 (e2e: a block's community and next hop, and a replaced route, are checked at the peer)

Two end-to-end tests checked less than their names say. Both now read what GoBGP decoded, for
IPv4 and IPv6, and compare the whole path:

- `originated_route_with_blackhole_community_propagates` looked for the BLACKHOLE community
  (RFC 7999 §5) only in ironbgpd's own Loc-RIB. A block that reaches the router without it is
  not enforced. It now requires that community and no other at the peer, with our address as the
  next hop (RFC 4271 §5.1.3).
- `re_originate_same_prefix_replaces_route` did not check that the replacement reached the peer.
  It now requires exactly one path there, with the new attributes and none of the old
  (RFC 4271 §3.1, §9).

`gobgp_paths` and `wait_for_only_gobgp_path` in the harness read GoBGP's RIB; `originated_med.rs`
uses the same reader. No daemon change: both tests pass against the code as it was.
