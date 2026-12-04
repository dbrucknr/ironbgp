## 2026-12-04 (pathvector-session: messages that do not decode get their NOTIFICATION — issue #101)

Only a bad header and an unrecognized OPEN optional parameter drew a
NOTIFICATION. An OPEN with another version, a malformed capability, or an
UPDATE with an impossible length or prefix closed the connection silently, and
the session reported it as a TCP failure.

- The NOTIFICATION now follows RFC 4271 §6: Unsupported Version Number with
  Data `00 04`; OPEN Message Error subcode 0 for a malformed capability or
  parameter; Bad Message Length for an OPEN, UPDATE or ROUTE-REFRESH below its
  minimum; Malformed Attribute List or Invalid Network Field for a broken
  UPDATE. A malformed NOTIFICATION is never answered (§6.4).
- The failure is its own FSM event (`FsmInput::DecodeFailed`). §8.2.2 chooses
  by state: an undecodable UPDATE before Established, or OPEN in Established,
  is a Finite State Machine Error. The session goes to Idle and restarts after
  the IdleHoldTimer; before, `OpenSent` went to Active as for a lost
  connection.
- A malformed NOTIFICATION now ends the session as `TerminationReason::Notification`,
  so a Graceful Restart peer without the "N" bit is flushed (RFC 4724 §4).
- API: `FramingError::Codec` carries a `DecodeFailure`; a message below its
  type's minimum length decodes to `CodecError::InvalidLength`.

Tests: real-socket cases in `tests/error_recovery.rs`, per-state FSM cases in
`fsm/decode_failure_tests.rs`, and daemon route retention in
`daemon/gr_notification_tests.rs`.
