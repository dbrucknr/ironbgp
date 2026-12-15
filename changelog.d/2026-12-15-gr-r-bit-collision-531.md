## 2026-12-15 (ironbgpd, ironbgp-session: the Restart State bit after a restart the daemon can tell, and the Graceful Restart collision override — issue #531)

**The R bit.** RFC 4724 §4.1: "To re-establish the session with its peer, the
Restarting Speaker MUST set the "Restart State" bit". The bit came from
`[daemon] restarting` alone, for `graceful_restart_time` seconds after
startup, so `forwarding_state_after_crash = "replay"` with `restarting =
false` (the pilot's settings) sent F = 1 with R = 0 after a crash, and so did
a recorded planned restart and an intact store. A start now counts as a
restart when `restarting = true`, when it believed a planned-restart record,
or when `forwarding_state_after_crash` is on in either mode; R is then set on
the first OPEN to each peer until this process's first Established session
with it, however the replay hold ends, and with no time limit (the window had
no RFC basis, #174). A reconnection within the process still has R = 0
(§4.2). Every first OPEN with F = 1 now has R = 1. With every setting off a
crash is still not detected; `restarting` remains the override. ADR-027's
amendment. Tests: `daemon::gr_local::tests` (the rule over every input, the
F ⇒ R invariant), `daemon::replay_forwarding_tests::with_the_setting_every_first_open_sets_r`,
and against the binary `a_reconnect_within_the_process_is_not_a_restart` and
the R assertions of `tests/forwarding_state_after_crash_replay.rs`,
`forwarding_state_after_restart.rs` and `forwarding_state_after_crash.rs`;
negative control `RestartOnlyWhenConfigured`.

**The collision override.** RFC 4724 §5 replaces an Established session with
a new connection from the same peer only "if the Graceful Restart Capability
with one or more AFIs/SAFIs has been received for the session", and §3 has
the receiver "ignore all but the last instance". `peer_has_graceful_restart`
took any instance and ignored the families, so a new connection from a
helper-only peer (no family) replaced the session instead of being closed
(RFC 4271 §6.8). It now reads the last instance and requires a family. Each
override is logged at INFO and counted in
`ironbgp_session_gr_collision_override_total{peer}`. Tests:
`fsm::tests::collision_override_needs_a_family_in_the_last_instance` and its
property test, `transport::tests::gr_collision_override` over real TCP;
negative control `CollisionOverrideOnAnyGracefulRestart`.
