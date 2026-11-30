## 2026-11-30 (session: retry after rejected OPENs and FSM errors — issue #164)

A rejected OPEN or a Finite State Machine Error left the session in Idle with no
`ConnectRetryTimer`, so a peer that was misconfigured once stayed down after it
was fixed, until it was removed and added again. Reproduced for a wrong peer AS,
an unacceptable hold time, a bad BGP identifier, and unexpected messages in
OpenSent, OpenConfirm and Established.

Every teardown the caller did not ask for now starts the timer (RFC 4271 §8.1.1
leaves this to local policy). The NOTIFICATIONs are unchanged (§6.2, RFC 6608
§4). `ManualStop` and `SessionCommand::Notification` still keep the session down
and cancel a pending retry. One rejection is still not retried: a peer lacking a
required capability (RFC 5492 §3, "SHOULD NOT be re-established
automatically"). `pathvectord` requires none.

The interval now has a floor of one second (`MIN_CONNECT_RETRY_TIME`). With
`connect_retry_time = 0`, a peer answering every OPEN with a bad header or a
NOTIFICATION was dialled several thousand times a second. There is still no
backoff or retry limit (issue #225).

Tests: `pathvector-session/tests/error_recovery.rs`,
`pathvector-session/src/fsm/restart_tests.rs`.
