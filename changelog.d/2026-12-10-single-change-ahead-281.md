## 2026-12-10 (pathvectord: a single change goes ahead of a batch's backlog to each peer — ADR-082, #281)

ADR-064 bounded how long a single `OriginateRoute` or `WithdrawOriginatedRoute` waits for
the state lock during a large batch, but not how long it waits to reach a peer. A batch's
routes are owed to each session oldest first, so with a peer that reads slower than the
daemon applies batches, a block made during the load was sent after the whole backlog.
Measured at the peer (a new `#[ignore]` measurement,
`crates/pathvectord/tests/urgent_during_batch.rs`, release build, loopback, 3
interleaved runs): 2.9M /32s in batches of 100,000 to a peer reading 1 MB/s, a block
reached it after 6.6–6.9 s at p99 (8.4–8.5 s during the withdrawal), against the
provisional 500 ms target.

Now whatever a session still owes for a single change's prefix goes ahead of its other
later changes. Each UPDATE is still built from the Adj-RIB-Out when it is sent, and a
prefix is pending at most once, so only the order between prefixes changes (RFC 4271
§9.2 does not order them); the prefix keeps its place in the set's age, so the
`CompleteReplay` barrier and the oldest-pending metric are unchanged. Same measurement
after: 376–389 ms at p99 during the load, 445–451 ms during the withdrawal, which is what
the session's queue and the sockets hold at 1 MB/s. A peer that keeps up, and steady
state, are unchanged (p99 7–13 ms during the load, under 1 ms steady).

Tests: `a_single_change_during_a_batch_backlog_goes_ahead_of_it` (fails on `main`: the
block arrived 6,002 UPDATEs after it was made, now 18), its negative control
`the_backlog_check_fails_when_single_changes_wait_behind_the_batch`, `DirtySet` unit
tests, and single-change steps in the outbound model proptest.
