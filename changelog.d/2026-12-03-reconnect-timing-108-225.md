## 2026-12-03 (pathvector-session, pathvectord: automatic restarts wait on a damped IdleHoldTimer, bounded per RFC 4486 §4, and `StartPeer` — issues #108, #225)

A session that ended without being stopped waited the ConnectRetry interval
(120 s by default) in Idle before dialling again, refusing the peer's own
connections meanwhile. With one peer carrying blocking routes, that was two
minutes without them after any reset, longer than a Graceful Restart peer's
Restart Time unless that was raised. A stale ConnectRetryTimer expiring in Idle
also restarted the session, although RFC 4271 §8.2.2 says Event 9 in Idle "does
not cause change in the state of the local system".

Every automatic restart now waits on the RFC 4271 §8.1.1 IdleHoldTimer ("the
length of time the BGP peer is held in the Idle state prior to allowing the
next automatic restart"), 1 s by default; its expiry (§8.1.3 Event 13) starts
the session in Connect. The ConnectRetryTimer only paces dials in Connect and
Active and is stopped on the way to Idle. Restarts are damped
(`DampPeerOscillations`): each one after a session that lasted under a minute,
or never established, doubles the hold, up to 60 s; a minute Established, or a
`ManualStart`, resets it.

RFC 4486 §4 recommends damping after a Cease "Administrative Shutdown", "Peer
De-configured", "Connection Rejected" or "Out of Resources", and says "An
implementation SHOULD impose an upper bound on the number of consecutive
automatic retries". After 10 such refusals in a row (a Hard Reset judged by the
subcode it wraps, RFC 8538 §3.1) the session stays in Idle until started. The
daemon applies the same bound to `max_prefixes_restart` restarts: after 10 in a
row, the next time over the limit latches the peer.

New per-peer settings: `idle_hold_time` (1), `max_idle_hold_time` (60) and
`automatic_retry_limit` (10; `0` for no bound). `pathvectord check` refuses a
zero, an inverted pair, and an `idle_hold_time` that is not under
`graceful_restart_time` (RFC 4724 §4.2). New write RPC `StartPeer`: the
"administrative intervention" that starts a held-down session and releases a
maximum-prefix hold-down, keeping the peer's settings. Its `Start` is
queued after any hold-down stop the daemon has already decided for the
session; until that stop is queued it answers `UNAVAILABLE`.

Tests: `tests/reconnect_timing.rs` (real TCP, default 120 s ConnectRetry)
checks the 1 s redial, the prompt refusal of a redial during the hold, the
doubling, and the bound for a Cease and a Hard Reset; all five fail on the
previous code. `fsm::idle_hold_tests` covers every Idle-bound teardown and
`rfc4271_8_2_2_idle_ignores_connect_retry_expiry`.
`daemon::prefix_restart_tests` covers the maximum-prefix bound (fails with the
bound removed) and `StartPeer`.

`PILOT_RUNBOOK.md` recommends, for the pilot, `automatic_retry_limit = 0`
(a stated departure from RFC 4486 §4's SHOULD, paired with a session-down
alert) and a `connect_retry_time` of 5 to 10 s.
