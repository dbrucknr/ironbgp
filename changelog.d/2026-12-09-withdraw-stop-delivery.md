## 2026-12-09 (pathvector-session, pathvectord: a withdraw stop waits for its peers until just before the deadline, and exits 3 when one may not have read its Cease — ADR-075, follows #344)

In an IOS-XR lab run at about 2.9M routes, one `withdraw` stop in three left the router
holding our routes as stale until its restart timer ended. The daemon had written the Cease
and was draining the connection until the router ended its side, but stopped at half of
`shutdown_deadline` (2.5 s by default, and never more than the session's 5 s close deadline,
however large the deadline). Closed while the router could still send, the connection was
reset by the router's next segment (RFC 9293 §3.6.1, SHLD-3); a reset makes the router's TCP
flush what it had not read (§3.10.7.4), and without the Cease RFC 4724 §4.2 has it keep our
routes as stale. The daemon logged the expiry and counted it, and exited 0.

Now a stop holds every close drain until 250 ms before `shutdown_deadline` (never before the
sessions' half), and waits for them beside the kernel step, so a stop whose peers end their
side is no slower and none takes longer than the deadline. At expiry the connection is read
once more before it is closed, so that the close itself is not a reset. A `withdraw` stop that
did everything else but has a peer that had not ended its side exits **3**; `1` still takes
precedence, and `retain` stops are unaffected. The WARN lines and
`pathvector_session_close_drain_expired_total` stay. Removing a peer at runtime keeps the 5 s
close deadline. The exit status is proposed, pending the owner's veto: one match arm reverts it.

`shutdown_deadline` is now the setting for a slow peer; keep `TimeoutStopSec` (or a container
runtime's stop timeout) above it. The time the target router takes at full table is an open
gate in PRODUCTION_READINESS.md.

Tests: `pathvector-session` `close_drain_no_reset` (a KEEPALIVE during the drain is read and
acknowledged and the close sends no reset; control: data after a drain gave up is reset);
`shutdown_drain_tests` (the held deadline, past the close deadline, the counter, a drain
expired before the stop not counted); `coordinator` and `bootstrap::exit_code_tests`;
`tests/shutdown.rs` `withdraw_stop_exits_3_*` (fails before the change: exit 0),
`withdraw_stop_exits_0_when_the_peer_speaks_during_the_drain_then_ends_its_side`,
`retain_stop_exits_0_*`.
