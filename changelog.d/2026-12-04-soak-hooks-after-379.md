## 2026-12-04 (pathvector-loadtest: stalled-peer checks follow the no-reset outbound contract — #281)

PR #379 (#281 part 2) removed the reset of a peer whose outbound queue is full:
the work now waits for room, and only the RFC 9687 `SendHoldTimer` closes a peer
that stops reading. The soak harness still required the old reset, so its next
run would have failed a correct daemon and passed one that resets peers.

Revised from that contract and RFC 9687 §4.3, §5, §6, §7 and §9:

- `slow-peer-cut-off-others-unaffected` becomes
  `slow-peer-held-others-unaffected`: during a stall far shorter than the
  `SendHoldTime`, the session is kept, the queue backs up
  (`pathvectord_bgp_outbound_queue_full_total`), and the others converge on
  time. `slow-peer-recovers` now requires the current table, withdrawals
  included, on the same session, and nothing left pending.
- `overflow-from-management-changes-acted-on` now requires that what a stalled
  peer is owed from management changes alone reaches it once it reads again,
  on the same session, instead of requiring the session to end.
- `batch-larger-than-update-channel` and `table-dump-larger-than-update-channel`
  are required: delivery on a session that stays up, with a full queue shown.
- New required hook `stalled-peer-closed-by-send-hold-timer`: a peer that stops
  reading for good stays up until its `SendHoldTime` (480 s here) and is closed
  then, as the peer sees on its own socket (end-of-file or a reset, recorded
  within 10 s of the first recorded sign of the end; reading a NOTIFICATION on
  a connection left open is not a close), with NOTIFICATION
  8/0 if one is read and never Cease / Out of Resources,
  an error logged and the reason reported; the others are unaffected. It adds
  about 8.5 minutes to each full run.
- The cap of 200 on `burst_routes`, which avoided the old reset, is removed.
- The harness configuration caps `max_idle_hold_time` at 2 s and sets
  `automatic_retry_limit = 0`: since PR #383 the daemon damps a peer whose
  sessions keep ending, and the workload resets the same peers every cycle, so
  a smoke run on `main` aborted waiting for one. Recorded with the other timer
  workarounds.
- `soak --fail-fast` ends a run at its first failed check or hook, so that a
  negative control against a broken daemon holds a host for minutes, not a
  whole run.

Each verdict is a pure function with unit tests that reject the pre-#379 reset,
dropped pending work, a missing `SendHoldTimer`, a wrong NOTIFICATION and a late
or early close. Recorded with `--reproduce` and full smoke runs against `main`
and against copies with each defect put back; see the harness README.
