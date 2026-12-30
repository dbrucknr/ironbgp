## 2026-12-23 (ironbgpd: every iBGP speaker ignores a route it originated itself — issue #356)

A route reflector may send a router its own route back, with that router's BGP Identifier as the
`ORIGINATOR_ID`. ironbgpd ignored such a route only when it was a reflector itself. As a reflector's
client, or a plain iBGP speaker, it stored the route and could select and install it.

RFC 4456 §8: "A router that recognizes the ORIGINATOR_ID attribute SHOULD ignore a route received
with its BGP Identifier as the ORIGINATOR_ID." The check now runs on every internal session. The
handling is the one a reflector already used (ADR-014): the looped announcement is treated as
withdrawn, so the peer's older route for the prefix goes too, and the UPDATE's own withdrawals
apply. No NOTIFICATION is sent.

The `CLUSTER_LIST` check still runs only on a reflector, the only speaker with a `CLUSTER_ID`. Setting
`cluster_id` without an `is_rr_client` peer does not enable it. From an external peer or a
confederation member both attributes are still discarded (RFC 7606 §7.9, §7.10), so they can't make
us ignore a route.

Tests: `rr_loop_tests::{a_speaker_without_clients_ignores_a_route_it_originated,
a_speaker_without_clients_applies_the_withdrawal_in_a_looped_update}` failed before the fix, for IPv4,
IPv4 in `MP_REACH_NLRI` and IPv6. `a_speaker_without_clients_keeps_every_other_reflected_route` and
`our_originator_id_from_an_external_peer_is_no_loop` guard the limits of the check.
