## 2026-12-20 (ironbgpd: no pause under the state lock when a large pending set drains — issue #286)

Each session's pending sets (`DirtySet`, the prefixes it still owes its peer) had three costs that
were cheap on average but not per call, all under the state lock and outside the hold budget
(ADR-022, ADR-068):

- The order lists kept a stale record for each prefix sent or set aside out of order, and the next
  mark or removal rebuilt a list from all of its records once stale ones outnumbered live ones two
  to one. Draining 50,000 prefixes newest first, one removal looked at 50,001 records; at a full
  table, millions.
- When a set emptied, its entries table, sized to the most that was ever pending, was freed in
  place.
- Reading the age of the set dropped the batch times before the oldest pending prefix one at a time:
  50,000 in one call once a prefix pending since the first batch went.

A set now keeps exactly one record for each pending prefix: the mark order in a B-tree of blocks of
16 consecutive sequence numbers, each with a bitmap of those present (`SeqOrder`), and the prefixes
put ahead in a B-tree by their turn. Every mark, move and removal acts on that record alone, a
block is freed as soon as it empties, and the age of the set is the first record of two lists. The
batch times are cut at a binary search. The entries table of an emptied set goes to the pump, which
drops it off the lock with `retire_off_lock`, as #674 does for waiting withdrawals; `WatchRoutes`
subscriptions do the same.

The price is a little constant work on the common path. Rough numbers from a shared machine (release
test build, best of three runs): a 500,000-route load to two peers 1,532–1,570 → 1,575–1,611 ns a
route (about +2.5%), an initial walk to one peer 633–639 → 655–667 ns a route (about +3.5%). A plain
B-tree of records, tried first, cost +2–8%. A quiet-machine measurement is still to be made.

The waiting withdrawals' table (#674) and these now choose to free off the lock by their number of
segments: `capacity()` of a table emptied by removals counts only the room its deleted slots left
(34,894 for a table that held 50,000), so it could pass a large table as small.

Tests: `daemon::outbound_queue::tests::a_pending_set_drains_at_the_same_cost_however_many_are_pending`
(at most 4 units of work a call with 50,000 pending; 50,005 on the old code),
`an_emptied_set_keeps_its_storage_for_the_pump`, and
`transient_coverage_tests::what_a_large_pending_set_took_is_freed_off_the_lock`. Negative controls
`Mutant::PendingRebuiltOnDrain` and `Mutant::PendingDroppedInPlace` make them fail.
