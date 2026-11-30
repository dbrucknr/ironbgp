## 2026-11-30 (pathvectord: a peer is no longer sent its own address as the next hop of an originated route)

RFC 4271 §5.1.3: "A route originated by a BGP speaker SHALL NOT be advertised to
a peer using an address of that peer as NEXT_HOP." There was no such check, for
either address family. Originating a route whose next hop was an internal or
confederation peer's address sent that peer its own address, which it must
ignore (§6.3).

That peer is now sent the daemon's own address, as §5.1.3 says to for an
internal peer: the session's local address for IPv4 (the router ID on an IPv6
session), `local_ipv6` for IPv6. With no `local_ipv6` the route is not sent to
that peer, and one already advertised to it is withdrawn. Other peers are still
sent the requested next hop. Routes learned from peers are unchanged.

Only the address the session is with is known to be the peer's. A next hop that
is the peer's address in the other family (for example IPv6 NLRI over an IPv4
session) or on another of its interfaces is still sent as given.

Proved by `daemon/originated_peer_next_hop_tests.rs` (both families, internal
and confederation peers, later sessions, both RPCs, withdrawal), unit tests in
`egress.rs`, and a test that learned routes are untouched.
