## 2026-12-01 (pathvectord: MAX_BATCH_HOLD documented as a coalescing budget; batch boundaries tested)

Review of #324. `MAX_BATCH_HOLD` limits how long a batch keeps taking
further queued events, not how long the write lock is held: the batch's
first event, an event in progress when the budget runs out, and the final
flush all run to completion, so a single large event (a full-table peer
teardown, about 2.3 s; a session's initial dump) still holds the lock that
long. The documentation said otherwise and now does not. The "≤ 50 ms"
holds reported for `loadtest --scenarios converge` are measurements of that
scenario, not a guarantee. The constant stays internal until a deployment
shows a need for another value.

New test `batch_boundaries_do_not_change_the_outcome`: the same twenty
announcements and five withdrawals, run as one coalesced batch and with a
spent budget (a boundary after every event), leave the same Loc-RIB and the
same routes at a peer whose export policy accepts. It fails if a boundary
drops the event it was about to take.
