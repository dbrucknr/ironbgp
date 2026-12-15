## 2026-12-15 (ironbgp-lab judge: every failure case with Graceful Restart on, expiry inside an outage, partitions at XRd — issue #283)

`ironbgp-lab judge --graceful-restart` runs each scenario with the pilot's
Graceful Restart settings (a Restart Time of 120 s, `replay_timeout = 60`,
`shutdown_mode = "retain"`, `forwarding_state_after_crash = "replay"`, a
restart marker, `fib_install = false`) and Graceful Restart on at the
router; the controller calls `CompleteReplay` at the first start and after
each replay. Three new verdicts are derived from RFC 4724 §4.1 and §4.2,
RFC 8538 §2 and §4, ADR-062 and ADR-073: `judge.gr.open` (the speaker's
Restart Time, "N" bit, families and its Restart State and Forwarding State
bits on every OPEN), `judge.gr.eor.<f>` (one End-of-RIB per session and
family, never before `CompleteReplay`, after the initial table) and, at FRR,
`judge.gr.retained.<f>` (the router's table read during the outage: every
route the last session left, stale, where the RFC has the router keep
them, none where it removes them; nothing stale at the end). Where the
router keeps a route stale past the session's end, `judge.latency` takes
the next End-of-RIB, not the close, as what delivers a withdrawal. The
decoder now reads the Graceful Restart capability and End-of-RIB markers.
A new scenario, `speaker-outage`, kills ironbgpd and withdraws routes, lets
two expire and adds one while it is down; the partitions gain routes that
expire inside the cut. `partition-short` and `partition-long` now run at
XRd too, cutting BGP alone (TCP port 179) since the session shares the
management network. New negative controls (`judge-controls
--graceful-restart`): `gr-force-r`, `gr-no-crash-f`, `no-complete-replay`
and `gr-withdraw-stop`.

`judge.latency` dates the end of each session but the last by the earliest
of its captured close, the next session's start and the negotiated Hold
Time after the speaker's last message (RFC 4271 §4.2, §6.5, §6.8; RFC 4724
§4.2), and lists the three in `session_ends`. `ironbgp-lab rejudge` judges a
recorded run again offline and prints each verdict beside the recorded one.
