## 2026-12-14 (ironbgpd, ironbgp-session: `forwarding_state_after_crash = "replay"`, F = 1 after a crash by configuration — issue #569, part 1)

ADR-073's amendment (option 2) retires the originated-route store: its only
output was the permission to set the Forwarding State bit after a crash, and
what a Graceful Restart peer relies on when it sees F = 1 is already
guaranteed without it. The whole replayed set precedes End-of-RIB, which
never goes without `CompleteReplay` (ADR-062), and the peer's stale timer
(RFC 8538 §4.1), where the router runs one, bounds the rest. This adds the replacement.

`[daemon] forwarding_state_after_crash` now takes `false`, `"store"` (what
`true` meant, and still means) or `"replay"`. With `"replay"` the first OPEN
to each peer sets F for IPv4 and IPv6 unicast after any restart, by
configuration (RFC 4724 §4.1, "Unless allowed via configuration"), provided
the controller's `CompleteReplay` released the replay hold before any
session started. If the replay timeout releases the hold instead, every
first OPEN of the process has F = 0, a peer added later included, and
End-of-RIB still waits for `CompleteReplay`. Nothing is written to disk, and
a store an earlier `"store"` start left is removed. The mode is refused at
load without `replay_timeout > 0`, as the store mode is, with the same other
conditions. The worst case is the store's: a block withdrawn while the
daemon was down stays at the peer until End-of-RIB, or until the peer's
stale timer if `CompleteReplay` never comes, so the mode is safe only where
the receiving router's stale timer is enabled and finite (RFC 8538 §4.1 lets
it be disabled): verify it per deployment.

Held sessions are spawned with F = 0 and, when `CompleteReplay` releases
them, given their first OPEN's capabilities with a new session command,
`SessionCommand::SetCapabilities`, applied only while the session is Idle
and has never been Established.

The store mode is unchanged; it is removed once the XRd restart scenario has
shown `"replay"` (#569). Tests: `tests/forwarding_state_after_crash_replay.rs`
(the binary, SIGKILL, a peer on loopback: the replay first, the timeout
first, a controller gone mid-replay, refused without `replay_timeout`),
`daemon::replay_forwarding_tests` with three negative controls, the F
decision over all 48 combinations of its inputs, a property test of the
replay gate, and validation tests with a negative control.
