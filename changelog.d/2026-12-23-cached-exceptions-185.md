## 2026-12-23 (ironbgp-sys: cached path MTUs and redirects are not mirrored as routes — issue #185)

When a router reports a smaller path MTU, or a redirect, the kernel caches it for that one
destination. From Linux 5.3 a route dump lists these exceptions as host routes with
`RTM_F_CLONED`, and the snapshot of the kernel's routes took them for real ones at startup
and at every resynchronization. No notification reports their end, so a next hop with one
stayed reachable after its route was withdrawn, until the next resynchronization. In IPv4 an
exception to a BGP route also made its destination count as reachable through an IGP, because
the kernel does not say which protocol it came from. In IPv6 it was counted among the BGP
routes the daemon warns about at startup.

They are now left out by their flag wherever a route message is read: dumps, the re-read of
an IPv6 sibling set, and notifications, where the kernel does not send them. Asking the kernel
to leave them out (`NETLINK_GET_STRICT_CHK`) would do so only for dumps, and would need
different dump requests.

Tests: `an_ipv4_path_mtu_exception_is_not_a_route` and `an_ipv6_path_mtu_exception_is_not_a_route`
have a live kernel learn a path MTU from an ICMP error, for a snapshot that starts after it and one
that resynchronizes; `a_cached_exception_is_not_a_route`,
`a_cached_exception_to_a_bgp_route_is_not_reported` and `a_reread_ignores_cached_exceptions`
need no privileges.
