## 2026-12-03 (pathvectord, pathvector-session: Peer De-configured on removal and the RFC 6286 BGP Identifier rules — issues #226, #99, #367)

`RemovePeer` sent Cease / Administrative Shutdown (6/2), plain or inside a Hard
Reset. RFC 4486 §4 says a speaker that de-configures a peer "SHOULD send ...
"Peer De-configured"". It now sends Cease / Peer De-configured (6/3), inside a
Hard Reset when the RFC 8538 "N" bit was exchanged, as before. A configured
`shutdown_message` is no longer sent on removal: RFC 9003 §2 allows one only
with subcode 2 or 4 (ADR-024). It is still sent when the daemon stops. The
other Cease send sites were audited against RFC 4486 §4 and are unchanged
(`RFC_AUDIT.md`).

The session refused BGP Identifiers that read as multicast or broadcast
addresses, the RFC 4271 §6.2 rule that RFC 6286 §2.2 replaced: only zero, or our
own identifier from an internal peer, is Bad BGP Identifier. They are accepted
now. A confederation Member-AS peer with our identifier is refused, since RFC
6286 §3 treats the whole confederation as one AS.

A connection collision between equal identifiers, which RFC 6286 allows between
external peers, kept the existing connection on both sides, so two speakers
could each close the connection the other kept. RFC 6286 §2.3: "the connection
initiated by the BGP speaker with the larger AS number is preserved". The
tie-break compares four-octet ASes when both OPENs carry the capability (RFC
6793 §4.1), otherwise the `my_as` fields.

Tests: `removal_is_a_hard_reset_exactly_when_the_n_bit_was_exchanged`,
`remove_peer_with_shutdown_message_sends_peer_deconfigured_without_it`,
`test_multicast_and_broadcast_shaped_bgp_ids_are_accepted`,
`test_confederation_member_with_same_bgp_id_is_rejected`,
`equal_identifiers_keep_the_connection_initiated_by_the_larger_as`, and four
two-speaker `equal_identifiers_*` tests in both arrival orders with two- and
four-octet ASes. Tests that asserted subcode 2 on removal, or the RFC 4271-only
rejection of multicast and broadcast identifiers, were corrected.
