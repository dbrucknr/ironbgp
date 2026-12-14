## 2026-12-14 (ironbgpd: LOCAL_PREF is sent to every internal peer, and never to an external one — issue #369)

RFC 4271 §5.1.5: "LOCAL_PREF is a well-known attribute that SHALL be included in all
UPDATE messages that a given BGP speaker sends to other internal peers", and "A BGP
speaker MUST NOT include this attribute in UPDATE messages it sends to external peers,
except in the case of BGP Confederations". A route with no LOCAL_PREF of its own (an
originated route without one, or one learned from an external peer with no import
policy setting it) went to internal peers without the attribute. And an export policy
that set LOCAL_PREF toward an external peer put it on the wire, since `prepare_outbound`
removed it before export policy ran.

`outbound::egress_local_pref` now settles it after export policy, in both families: toward
an internal or confederation-member peer (RFC 5065 §5.2 removes the restriction, §5.3
has members select as within one AS) a route without one gets `LocalPref::DEFAULT`
(100), the degree of preference selection gave it; toward an external peer it is
removed. A policy-set value toward an internal peer is kept. The Adj-RIB-Out holds what
is sent, so the "unchanged" check compares what the peer receives.

Tests in `outbound_local_pref_tests.rs` read the attribute from the encoded UPDATE
(IPv4 and IPv6, each peer type, a property test over the value), and the system model's
`issue_369_local_pref_is_sent_to_internal_peers` is no longer ignored, its tolerance
removed. Negative control `EgressLocalPrefOff`, found by both. The origination golden
file was re-recorded: only LOCAL_PREF 100 was added to the iBGP announcements.
