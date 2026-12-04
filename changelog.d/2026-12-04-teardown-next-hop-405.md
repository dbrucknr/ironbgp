## 2026-12-04 (pathvectord: a session loss re-sends only what changed, with each peer's next-hop setting — issue #405)

When a session ended, the daemon re-evaluated every IPv4 prefix in the
Loc-RIB for every other peer, treating each peer as if it rewrote the next
hop of originated routes. A peer set to `originated_next_hop_v4 =
"preserve"` was then sent:

- its originated routes again, with the daemon's own address as the next
  hop;
- a withdrawal of every route originated with `next_hop_requirement =
  EXACT`.

This happened because of an unrelated peer's loss, against ADR-018. A
`watch_routes` subscriber was also sent an event for every prefix in the
table.

Now only the prefixes whose best path the teardown removed or replaced are
re-propagated (RFC 4271 §9.2), each peer's next hops are treated by its own
settings, and RouteEvents go out for those prefixes only, as the IPv6 path
already did. At 3M routes this also takes about 0.4 s off the teardown's
hold of the state lock (#107).

Tests:
- `another_peers_session_loss_leaves_a_preserving_peer_unchanged`;
- `session_loss_emits_route_events_only_for_changed_v4_prefixes`.

Both fail on the previous code.
