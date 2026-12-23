## 2026-12-23 (ironbgp-sys, ironbgpd: no route is installed with this host as its next hop — issue #318)

RFC 4271 §5.1.3: "A BGP speaker SHALL NOT install a route with itself as the next hop."
An IPv4 route whose NEXT_HOP was another of the host's own addresses was installed with
the host as its gateway: next hops resolve in one routing table, and the host's addresses
are in another (`local`). Linux refuses such a gateway for IPv6, but the IPv6 route was
still selected and advertised, and in both families an address reached through a default
route was installed through that route's gateway.

- `ironbgp-sys` follows the host's addresses beside the resolving table
  (`FibSnapshot::is_own_address`, `own_addresses`), and `next_hop_v4`/`next_hop_v6`
  refuse a NEXT_HOP, or an immediate gateway, that is one of them.
- A **received** route with such a NEXT_HOP is ignored, as one with our session address
  already was (§6.3 (a)): kept in the Adj-RIB-In, not selected, installed or advertised.
- An **originated** route with one is still selected and advertised; only installing it is
  ruled out. It now counts in `ironbgpd_bgp_fib_routes_uninstalled`, with one warning per
  next hop.
- An address added or removed at run time is followed: the routes it touches are judged
  again, in bounded steps.

IPv6 link-local addresses and `::1` are not recognised, since other hosts have the same
ones.

Tests: `own_addresses_tests` (controls `OnlySessionAddressIsOwn`,
`OwnAddressChangeIgnored`, `OwnAddressImportInOneHold`),
`this_host_is_never_a_next_hop_to_install`, and on a live kernel
`an_address_assigned_to_the_host_is_not_a_next_hop_until_removed` and
`fib::kernel_tests::ipv4_address_of_this_host_is_never_a_gateway` / `ipv6_...`.
