## 2026-12-04 (pathvector-session: required capabilities are matched by what they define — issue #103)

A required capability was met by any capability with the same code, so a
session requiring IPv6 unicast accepted a peer offering only IPv4 unicast.

- A required Multiprotocol capability now needs that AFI and SAFI (RFC 4760
  §8). The Unsupported Capability NOTIFICATION names each missing one once.
- **API:** `required_capabilities` in `SessionConfig` and `FsmConfig` is now
  `Vec<RequiredCapability>`, whose variants hold only what is compared: a
  family for Multiprotocol, presence for Route Refresh, Extended Message,
  four-octet AS and Graceful Restart. Unrecognized codes can no longer be
  required.
- A required Role that the peer does not send is answered with Role Mismatch
  (RFC 9234 §4.2 strict mode) and, unlike Unsupported Capability, retried.

pathvectord requires no capability, so its behaviour is unchanged.

Tests: `fsm/required_capability_tests.rs` and, over TCP,
`tests/required_capability.rs`.
