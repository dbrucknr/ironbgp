## 2026-12-09 (pathvectord: an IPv6 next hop of ours is the session's own address; a session with none is reported — issue #309, ADR-076)

Where the daemon sends its own address as an IPv6 next hop (toward an eBGP
peer, under `next_hop_self`, and for a route originated with `""` or `::`),
every session was sent the single `[daemon] local_ipv6`, never its own local
address, so with several IPv6 sessions on different subnets at most one got an
address on its link. RFC 4271 §5.1.3's default is "the IP address of the
interface that the speaker uses to establish the BGP connection", and RFC 4760
§3 applies that rule to `MP_REACH_NLRI`. A session over IPv6 is now sent its
own local address; `local_ipv6` is the address for sessions that have none of
their own (over IPv4, or with a link-local local address, which RFC 2545 §3
does not let stand alone). An IPv4 route over an IPv6 session still carries
the router ID: RFC 8950's Extended Next Hop Encoding is not negotiated.

**Behaviour change:** with `local_ipv6` set, an IPv6 session is now sent its
own local address instead of `local_ipv6`.

A session that negotiates IPv6 unicast with neither address was sent no IPv6
route that needed one, silently. It now logs a WARN when it comes up and sets
the new gauge `pathvectord_bgp_ipv6_next_hop_missing{peer}` to 1 until it
ends. One rule (`RibSnapshot::own_next_hop_v4`/`_v6`) now serves every send
path, the `EXACT` next-hop check and the export readback.

Tests: `daemon/session_next_hop_tests.rs` (two IPv6 sessions on different
subnets, one over IPv4 and one link-local; a change, the initial table and an
origination, with and without `local_ipv6`; the gauge; the rule for each kind
of session address). Link-local next hops beside the global one remain #384.
