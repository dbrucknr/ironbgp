## 2026-12-17 (ironbgpd tests: the #523 batch-hold trace stamps the journal's hand-over — CI run 50120954549)

`with_a_store_a_single_change_waits_for_at_most_one_batch_hold` failed once in
CI coverage. It reported "a single change waited for 2 batch holds" while the
daemon's own count was 0. The daemon was right.

The test stamped a single change's journal grant when the change's thread next
ran after the hand-over. Since ADR-088, an originate batch applies its
state-lock holds without the journal, so holds made while that thread was
preempted were counted as waits. The hand-over is now stamped by the releasing
`Journal`, under the journal (test-only `Drop`). This is a test-only change.

Under CPU starvation with slow chunk writes, the old stamp failed 33 of 60 runs
and the new one passed 60 of 60. `Mutant::BatchHoldsJournal` (the pre-#523
behaviour) still fails the check. TESTING_LESSONS entry 25.
