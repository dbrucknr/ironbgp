## 2026-12-29 (ironbgpd: say when urgent changes do not get out — issue #806)

`/readyz`, `ironbgpd_peer_condition` and the log report `peer_urgent_changes_waiting` for a peer once a single or urgent
change has waited 5 seconds to be handed to its session (ADR-126). A slow load, or one with a `send_rate_limit`, never
raises it. The daemon stays ready.

Tests: against the binary, one single change behind a peer that has stopped reading, and a slow load with single changes in
it. Each has controls.
