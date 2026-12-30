## 2026-12-29 (ironbgpd: say when a peer is down or keeps dropping — issue #806)

`/readyz` could answer "ok" while no peer had a session. It now reports two degraded reasons, which name the
peers and say since when: `peer_down`, for a configured peer without a session for `[daemon] peer_down_after`
(new, 60 seconds unless set), and `peer_flapping`, for one whose sessions have ended three times within 15
minutes. The daemon stays ready and answers 200: a restart cures neither (ADR-124).

`ironbgpd_peer_condition{peer, condition}` has the same names, and the log has a line when one is raised and one
when it clears. Sessions held by `replay_timeout` are not down until they are released.

Tests: unit tests of the times with a controlled clock, and two tests against the binary, each with controls.
