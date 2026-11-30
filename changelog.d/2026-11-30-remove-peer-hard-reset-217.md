## 2026-11-30 (pathvectord, pathvector-session: removing a peer sends a Hard Reset when the "N" bit was exchanged — issue #217)

`RemovePeer` deleted the peer's routes but sent a plain Cease. With the RFC 8538
"N" bit exchanged, the peer then kept **our** routes for our restart time, which
§4 also forbids the sender to disregard.

* The Cease "Administrative Shutdown", with any `shutdown_message`, is now sent
  inside a Cease / Hard Reset (§3.1, §5.2) when both speakers set the bit on the
  last established session. Without the bit the bytes on the wire are unchanged.
* New `SessionCommand::HardStop(NotificationMessage)` in `pathvector-session`
  (a new enum variant, so an exhaustive `match` on `SessionCommand` needs an arm).
  `SessionCommand::Stop` and `Notification` behave as before.

Tests: `daemon::remove_peer_hard_reset_tests` (real sessions), `fsm::hard_reset_tests`,
and e2e `gr_phase2_rfc8538_remove_peer_makes_gobgp_drop_our_route`.
