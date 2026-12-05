## 2026-12-05 (pathvectord, pathvector-session tests: wait for what is checked, not for a fixed time — issue #253)

Several tests slept for a fixed time and then checked a result. On a loaded
machine a fixed wait can end before the code under test has acted. A check
that something happened then fails spuriously. A check that nothing happened
passes without testing anything. Each test now waits for the event it
depends on.

- `listener_md5_tests` (seven sleeps of a fixed 300 ms `APPLY_WAIT`):
  - **Command applied.** After `AddPeer` or `RemovePeer`, a test now sends
    `CompleteReplay` and waits for its answer. `CompleteReplay` is queued
    behind earlier peer changes, and with no replay gate it changes
    nothing.
  - **Listener socket replaced.** Tests that need the replacement wait until
    the key has been installed on the new socket. The live-kernel test
    records calls with a pass-through `Recorded<KernelTcpMd5>` port.
  - **Not routed.** A check that a connection was not routed now first
    waits for the daemon to close it, then checks that the session's
    channel is empty. It no longer counts on 300 ms of silence.
  - **Precondition.** `add_peer_without_password_installs_nothing` now checks
    that the peer was added before checking that nothing was installed.
- `event_loop_batches::remove_peer_clears_incoming_senders` (50 ms): waits
  for the `CompleteReplay` answer.
- `policy_cancel_tests::an_aborted_request_leaves_what_a_restart_would_give`
  (100 ms before `abort()`):
  - It now aborts only once the request is queued for the state lock, so it
    tests the interleaving its name promises.
  - The test holds a read lock. tokio's `RwLock` gives a queued writer every
    free permit, so a `try_read` fails once a writer is queued. The test
    polls `try_read` until it fails.
- `late_dial_tests` (200 ms, then `!is_finished()`): the sleep is removed.
  The fixed wait proved nothing. The test's later check proves the winner's
  connection was kept: the loser's stop must reach the winner over that
  connection.
- `outbound_pacing_tests::a_stuck_peer_is_closed_by_the_send_hold_timer_and_a_healthy_one_is_unaffected`:
  - **The bug.** Its "closed before its SendHoldTime" check was vacuous.
    The test slept for SendHoldTime + 2 s before measuring, so the check
    always passed.
  - **The fix.** A watcher now stamps the close when the daemon drops the
    session. The test checks that the span from the dial, which comes before
    establishment, to that stamp, which comes after the close, is at least
    the SendHoldTime. Load cannot make a correct close fail this check. A
    close that comes earlier than the SendHoldTime by more than the
    watcher's observation delay (a 5 ms poll, plus any scheduling delay)
    fails it.
- `pathvector-rib` `canonical_prefix` tests: compared whole routes, including
  `received_at`, which the builder stamps with the current second.
  - **The failure.** An expected route built just after a second boundary
    differed from the one in the RIB. `loc_rib_ipv4_default_route` failed
    once this way in a workspace stress run. This is the same shape as
    #440, but in the test oracle only.
  - **The fix.** The helper now fixes `received_at`.
  - **Check.** With a 600 ms sleep added to the helper, the old test fails
    every time and the new one passes.
- `outbound_pacing_tests::a_change_during_the_dump_reaches_the_peer_before_the_dump_ends`:
  - **The failure.** The test peer sent no KEEPALIVEs. Under load the dump
    outlasted the 90 s hold time, and the daemon correctly closed the
    session with Hold Timer Expired.
  - **The fix.** The peer now keeps the session alive.

Negative controls for the new waits. Each one breaks the condition a wait
relies on and shows that the test then fails. The committed controls use
two new `Mutant`s:
- `the_applied_wait_fails_when_add_peer_is_dropped` and
  `the_remove_peer_wait_fails_when_the_command_is_dropped`
  (`Mutant::PeerChangesIgnored`). The command processor drops `AddPeer` and
  `RemovePeer`, yet still answers the `CompleteReplay` queued behind them.
  Both tests fail.
- `the_refusal_check_fails_when_a_stale_connection_is_routed`
  (`Mutant::StaleInboundRouted`). `route_inbound` skips its re-check of the
  connection's stamp. The new `refused` helper waits for either the close or
  a routed connection, so the test fails at once rather than after a timeout.
- `a_read_is_refused_exactly_when_a_writer_is_queued` checks the detector
  the policy-cancel wait uses, in both directions.
- The policy-cancel test now asserts its precondition at the abort.

Two controls were temporary source edits, recorded in #445:
- A listener that never replaces its socket.
- A listener that admits a connection whose required key cannot be
  enforced.
