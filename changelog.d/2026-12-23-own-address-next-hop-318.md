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
- An address added or removed at run time is followed: a walk of the received routes
  finds those it touches and judges them again, in holds of at most 4,096 routes and
  2 ms, plus sending what changed. A further change during the walk starts it again for
  every address that changed since it began. Selection takes turns with it.
  `AdjRibIn::part` (new, `ironbgp-rib`) is what it resumes by.

With 1M IPv4 and 1M IPv6 routes from one peer (`lock_hold_survey_own_addresses`, release
build, four runs on a machine that was **not quiet**, so indicative only), the longest
hold of the state lock was 1.0 ms when the change touched no route (some 515 holds,
0.2-0.25 s in all) and 7.5 ms when it touched all of them (1,030-1,990 holds,
3.3-6.2 s in all).

IPv6 link-local addresses and `::1` are not recognised, since other hosts have the same
ones.

Tests: `own_addresses_tests` (controls `OnlySessionAddressIsOwn`,
`OwnAddressChangeIgnored`, `OwnAddressImportInOneHold`, `OwnAddressScanInOneHold`,
`OwnAddressWalkNotRestarted`, `OwnAddressWalkForgetsFirstChange`),
`this_host_is_never_a_next_hop_to_install`, and on a live kernel
`an_address_assigned_to_the_host_is_not_a_next_hop_until_removed` and
`fib::kernel_tests::ipv4_address_of_this_host_is_never_a_gateway` / `ipv6_...`.
