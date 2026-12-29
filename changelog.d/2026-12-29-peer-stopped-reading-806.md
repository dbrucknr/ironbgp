## 2026-12-29 (ironbgpd, ironbgp-session: say when a peer has stopped reading — issue #806)

A peer that stopped reading counted as up until the `SendHoldTimer` ended its session, after 8 to 9 minutes. `/readyz`,
`ironbgpd_peer_condition` and the log now report `peer_not_taking_updates` once its TCP has acknowledged nothing for 10
seconds, and clear it when it does again (ADR-125). The daemon stays ready. Linux only.

`ironbgp-session` looks at what was acknowledged every 2 seconds while anything is outstanding, no longer every 60. So a
peer that never reads again is closed after 480 to 482 seconds instead of up to 540. `SessionUpdates` has a new
field, `progress`.

Tests: against the binary, a peer that stops, then reads slowly; and a healthy peer that is sent one route and then
nothing. Each has controls.
