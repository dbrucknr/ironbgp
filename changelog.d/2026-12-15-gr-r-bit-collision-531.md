## 2026-12-15 (ironbgpd, ironbgp-session: the Restart State bit from a restart marker, and the Graceful Restart collision override — issue #531)

**The R bit.** RFC 4724 §4.1: "To re-establish the session with its peer, the
Restarting Speaker MUST set the "Restart State" bit"; §4.2: it "MUST NOT be
set unless the Receiving Speaker has restarted". The bit came from `[daemon]
restarting` alone, for `graceful_restart_time` seconds after startup, so
`forwarding_state_after_crash = "replay"` with `restarting = false` (the
pilot's settings) sent F = 1 with R = 0 after a crash. The daemon now keeps a
restart marker, new setting `[daemon] restart_marker`, required whenever
`graceful_restart_time > 0` and with no default: the first start creates it before any session
(written, the file and then its directory flushed), and nothing removes it.
A start that finds it sets R on the first OPEN to each peer, after a clean
stop or a crash alike, until this process's first Established session with
that peer, however the replay hold ends, and with no time limit (the window
had no RFC basis, #174). A first start, and a reconnection within the
process, have R = 0. F is decided as before, apart from R. If the marker
cannot be read, created or flushed, the start goes on with R = 0 as a
fallback, logs a WARN, reports `restart_detection_unavailable` as degraded,
and sets `ironbgpd_gr_restart_detection{state="unavailable"}` to 1.
`restarting = true` still forces R, now on every start, a first start
included.

**Upgrading (action needed).** A configuration with `graceful_restart_time >
0` and no `restart_marker` is now refused, at startup and by `ironbgpd
check`. Add, for example, `restart_marker = "/var/lib/ironbgpd/restart-marker"`
to `[daemon]`, on persistent storage the daemon's user can write (not `/run`
or a `tmpfs`); `ironbgpd check` warns if the directory is missing or not
writable by the user running it. Configurations without Graceful Restart need
nothing. The first start of this version finds no marker and counts as a
first start (R = 0); every start after it sets R. Remove `restarting = true`
where it was set for a restart: it now sets R on every start. ADR-027's amendment. Tests:
`tests/restart_marker.rs` (first start, clean restart, SIGKILL, a
reconnection, refused and failed starts, unusable markers),
`restart_marker::tests`, `daemon::gr_local::tests`,
`daemon::replay_forwarding_tests::r_follows_the_restart_marker`; negative
controls `RestartOnlyWhenConfigured`, `RestartWithoutMarker`,
`RestartWhenDetectionUnavailable`, `MarkerDirectoryNotFlushed`,
`RestartMarkerNotRequired`; `validation::tests::graceful_restart_without_a_restart_marker_is_refused`,
`validation::host::tests::a_restart_marker_directory_that_cannot_be_written_is_a_warning`,
`tests/check_command.rs`. A `restart_marker` that is also another file the
daemon uses (the planned-restart record, the originated-route store, the
configuration file, the sidecar, the FIB journal or a temporary file of
one) is refused, compared resolved; negative control
`MarkerCollisionUnchecked`.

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
