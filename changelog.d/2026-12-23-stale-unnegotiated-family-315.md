## 2026-12-23 (ironbgpd: stale routes of a family the new session did not negotiate are removed — issue #315)

A Graceful Restart peer could come back with an OPEN that lists IPv6 unicast in the Graceful Restart
capability with the Forwarding State bit set, but has no Multiprotocol capability for it. ironbgpd
kept that peer's stale IPv6 routes. The peer could not refresh or withdraw them, and its End-of-RIB
would have been discarded, so only `stale_route_time` (180 s by default, `0` for never) removed them.
The same happened to IPv4 routes when the OPEN listed other families only.

They are now removed as soon as the session is re-established, as for a clear F bit. RFC 4724 §4.2
does not name the case, so this is a local decision, recorded as ADR-110. A family that is negotiated
behaves as before.

Tests: `a_family_the_new_session_did_not_negotiate_is_removed` and
`a_family_negotiated_again_later_is_learned_afresh` failed before the fix.
