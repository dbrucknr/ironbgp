## 2026-12-20 (ironbgpd: a prefix that waited is offered once, not twice in one UPDATE — issue #700)

A pending prefix could be offered twice in one window, and packed twice into
one UPDATE. The lane that puts a prefix ahead of the other later changes
(ADR-082, `DirtySet::ahead`) drops its items lazily: an item is stale once
its entry stops being ahead, and both match by the entry's `seq`. A
withdrawal that waits (ADR-101) stops being ahead (`set_aside`), and when it
is not owed any more it goes ahead again (`offer_again`) with a second item
of the same `seq`. The first, still in the lane unless a window had trimmed
it from the front, was then live again. Reached by a single change and then a
withdrawal that waits behind a policy walk and is re-announced, or by a
prefix that waits and is offered again twice. Since #674.

Both copies are decided from the same Adj-RIB-Out in the same hold, so they
are the same announcement or the same withdrawal: never an announcement and
a withdrawal of one prefix. A release build sent the prefix twice in one
UPDATE's NLRI or Withdrawn Routes (or once in each of two consecutive
UPDATEs). That is well formed (RFC 7606 §5.3 lists what makes the field
incorrect, and a repeat is not among them), and a receiver applies it twice
to the same effect (RFC 4271 §3.1): a repeated announcement replaces the
route with itself, and a repeated withdrawal removes nothing more. What the
peer holds at the end, and the Adj-RIB-Out's record of what was sent, were
right.

Each entry now notes whether the lane has an item for it (`Entry::in_lane`,
in padding: no larger), and an entry that goes ahead again takes that item
back instead of adding one. Tests:
`outbound_queue::tests::a_prefix_that_waited_is_offered_once` (both
families, both ways in); the outbound model's shrunk case as a fixed
sequence, `issue_700_a_prefix_is_not_pushed_twice_in_one_batch`; and a
property test of the set's contract against a plain model,
`a_window_offers_each_prefix_that_does_not_wait_once`. Each fails without the
fix, and each has a negative control (`Mutant::LaneItemTwice`). The property
test is what finds this class: about 3% of its cases fail without the fix,
where the outbound model found it in none of 260,000 cases (CI's one hit was
a rare draw).
