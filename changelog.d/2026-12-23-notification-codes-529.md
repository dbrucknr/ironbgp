## 2026-12-23 (ironbgp-session, ironbgpd: four wrong answers to malformed input — issue #529)

None of these affects a peer that follows the RFCs.

- **A bad Marker is always Connection Not Synchronized** (RFC 4271 §6.1). The codec checked the
  Length first, so octets that are not BGP, an HTTP reply for instance, were answered with Bad
  Message Length. It now checks the Marker first, and no longer waits for the body that the octets
  after a bad Marker seem to announce.
- **An OPEN in the RFC 9072 extended format is Unsupported Optional Parameters**, as §3 of that RFC
  expects of a speaker without it. It usually got subcode 0, because its one-octet length, normally
  255, was taken for the length of what follows.
- **A capability longer than its RFC defines is malformed**: OPEN Message Error, subcode 0 (RFC 4271
  §6.2). The extra octets were ignored. This covers Multiprotocol, Route Refresh, Extended Message,
  BGP Role and Four-Octet AS. Graceful Restart still ignores octets after its last whole family.
- **A multicast or reserved prefix is ignored** (RFC 4271 §6.3): one inside 224.0.0.0/4, 240.0.0.0/4
  or ff00::/8. It was imported like any other, and on an internal session, which has no default
  reject, installed and advertised. It now stays in the Adj-RIB-In as ineligible, is logged at WARN
  (the session's first, then a summary at most every 60 s) and counted in the new
  `ironbgpd_bgp_nlri_ignored_total{peer, reason="semantic"}`. The rest of the UPDATE is used and the
  session stays up.

Tests, each failing without its fix: `a_bad_marker_is_not_synchronized_whatever_the_length_says`,
`an_extended_format_open_is_an_unsupported_optional_parameter` and
`an_overlong_capability_is_open_error_unspecific` (bytes over TCP), and
`daemon::ignored_nlri_tests`, whose mutants are its negative controls.
