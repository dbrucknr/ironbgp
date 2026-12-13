## 2026-12-13 (ironbgpd: non-transitive extended communities stop at an AS boundary — issue #549)

RFC 4360 §6: "If a route has a non-transitivity extended community, then
before advertising the route across the Autonomous System boundary the
community SHOULD be removed from the route. However, the community SHOULD NOT
be removed when advertising the route across the BGP Confederation boundary."
Both wire attribute builders cloned the whole EXTENDED COMMUNITIES list onto
every announcement, so a community with the T bit (0x40 of the type octet) set
reached external peers (found by #547, GEN-1). The builders now remove those
communities toward `External` peers, including from a confederation member to
a peer outside the confederation, and keep them toward `ConfedMember` and
iBGP peers. The rule runs when the wire attributes are built, after export
policy, so it also covers communities that an originated route or a policy
adds. When every community is removed, the attribute is left off rather than
sent empty. The Adj-RIB-Out still holds the route as policy left it, as it
does for MED.

Tests: `outbound_extended_community_tests.rs` (UPDATE bytes for IPv4 and
IPv6 to every peer kind, with mixed, all-non-transitive and transitive-only
sets; the exact octets of the mixed set; a community added by export policy;
a property over random community sets), and the FRR/GoBGP confederation e2e
test `non_transitive_extended_community_stays_inside_the_confederation`.
