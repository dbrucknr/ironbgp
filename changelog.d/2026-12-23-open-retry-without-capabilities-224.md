## 2026-12-23 (ironbgp-session: one OPEN without capabilities after a peer refuses them — issue #224)

A peer that does not know the Capabilities parameter answers our OPEN with OPEN Message Error /
Unsupported Optional Parameter. RFC 5492 §3: "the speaker SHOULD attempt to re-establish a BGP
connection with the peer without sending to the peer the Capabilities Optional Parameter." The
session sent the same OPEN for ever, so it never came up.

The next OPEN after such a refusal now omits the parameter. It waits the usual damped
`IdleHoldTime`, and the one after it carries the capabilities again, so a session loses them only
until its next reconnect. A session without them carries IPv4 unicast only, with two-octet AS
numbers and 4,096-octet messages, and uses none of the capabilities the peer lists.

The capabilities are still sent, so the session stays down as before, where one without them would
silently not be what was configured: a local or peer AS number above 65535 (RFC 6793 §4.2.1), a BGP
Role (RFC 9234 §4.1), Graceful Restart with a Restart Time (RFC 4724 §4.2), a required capability,
no IPv4 unicast, or a peer that has accepted them since the session was started (RFC 4724 erratum
6217). Each case logs a WARN. See ADR-107.

A session without capabilities looks Established like any other, so it is now marked while it
lasts: `PeerState.opened_without_capabilities` (field 18), `ironbgp peer get` and `peer list`, and
the gauge `ironbgpd_bgp_session_without_capabilities{peer}`. A refusal received only on a collision
candidate now earns the retry too.

Tests: `tests/open_retry_without_capabilities.rs` (bytes over TCP; both fail without the change),
`tests/open_retry_log.rs`, `src/fsm/open_retry_tests.rs`,
`a_candidate_completes_after_the_peer_refuses_our_capabilities`,
`a_refusal_on_the_candidate_alone_gets_the_open_without_capabilities`, and in `ironbgpd`
`rfc5492_3_the_default_peer_is_retried_without_capabilities` and
`a_session_without_capabilities_is_reported_while_it_lasts`.
