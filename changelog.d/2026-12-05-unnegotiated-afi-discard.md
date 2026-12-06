## 2026-12-05 (pathvectord: routes of an address family the session did not negotiate are discarded and counted — ADR-057)

pathvectord applied every IPv4 and IPv6 unicast route it received, whatever the
session had negotiated: an IPv6-only session's classic IPv4 NLRI, or an IPv4-only
session's `MP_REACH_NLRI` for IPv6, reached the Adj-RIB-In, the Loc-RIB, the FIB
and other peers. An End-of-RIB of a family that was not negotiated was recorded and
pruned that family's stale routes. RFC 4760 §8 requires each speaker to advertise a
family for it to be exchanged, and RFC 5492 §3 says a capability not advertised by
both peers "cannot be used".

Now, before any End-of-RIB handling or RIB change, each part of an UPDATE whose family
the session did not negotiate (the base Withdrawn Routes and NLRI fields for IPv4
unicast, each MP attribute for its family, and End-of-RIB markers of either form) is
discarded. The rest of a mixed UPDATE is applied. An OPEN with no Multiprotocol
capability still negotiates IPv4 unicast (ADR-055). No session is reset and nothing is
treated as withdrawn for this; malformed UPDATEs keep their RFC 7606 / RFC 4760
handling, which is judged on the UPDATE as received.

New metric `pathvectord_bgp_unnegotiated_family_discarded_total{peer, family, kind}`,
with closed label sets (`family`: `ipv4_unicast`, `ipv6_unicast`, `ipv4_multicast`,
`ipv6_multicast`, `other`; `kind`: `announcement`, `withdrawal`, `end_of_rib`). A
warning is logged at a session's first discard of each family, then at most one
summary a minute.

Tests: `daemon::unnegotiated_family_tests` (each case, built from wire octets; a mixed
UPDATE; End-of-RIB; reconnect with different capabilities; sustained input; malformed
controls; five committed mutants) and `daemon::family_gate::tests`.
