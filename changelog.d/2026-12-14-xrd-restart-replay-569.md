## 2026-12-14 (lab/xrd-restart: SIGKILL with `forwarding_state_after_crash = "replay"` — issue #569)

Two scenarios run the setting #572 added at Cisco XRd: `sigkill-replay`
(the controller's `CompleteReplay` before any session, so F = 1; the run
fails if any route of the table was missing at any poll or installed again,
as for a planned restart) and `sigkill-replay-timeout` (`replay_timeout`
releases the sessions, so F = 0). Both fail unless XR's own record of the
speaker's last OPEN shows the bit the scenario requires (RFC 4724 §4.1).
Every run now also saves XR's BGP configuration and records its Graceful
Restart timers, the stale-path timer that RFC 8538 §4.1 makes mandatory
among them. The negative controls also run with `sigkill-replay`.
