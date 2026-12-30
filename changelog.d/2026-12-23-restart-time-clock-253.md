## 2026-12-23 (ironbgpd: the Restart Time deadline is kept on tokio's clock — part of issue #253)

- `the_restart_time_deadline_updates_the_rib_gauges` failed on a loaded machine. The deadline for a
  restarting peer's routes (RFC 4724 §4.2) was taken from the standard library's clock, and the timer that
  waits for it runs on tokio's, which the test pauses. When the setup took more than a second of real time,
  the deadline fell after the moment the test checks. The deadline is now on tokio's clock, as the stale
  timer's is. The daemon behaves as before: outside tests tokio's clock is the standard library's.
- The `ironbgpd` integration tests print the end of the daemon's log when they fail. Seven tests in
  `shutdown.rs` once failed with "the daemon never dialled the peer", which does not say why; their cause is
  not known.
