## 2026-12-20 (ironbgpd: tests that a prefix that waited is offered once, not twice in one UPDATE — issue #700)

From #674 until #694 (#286), a pending prefix could be offered twice in one
window and packed twice into one UPDATE. The lane that puts a prefix ahead of
the other later changes (ADR-082) dropped its items lazily, matching them to
their entry by `seq`. A withdrawal that waits (ADR-101) left its item there,
stale (`set_aside`). When the withdrawal was no longer owed, `offer_again`
added a second item with the same `seq`, and the first turned live again. It
was reached by a single change followed by a withdrawal that waits behind a
policy walk and is re-announced, or by a prefix that waits and is offered
again twice. #694's lane, keyed by a ticket and emptied of the entry's item
in `set_aside`, holds at most one item per entry and so already prevents it.
This entry adds the tests.

Both copies were decided from the same Adj-RIB-Out in the same hold, so they
were the same announcement or the same withdrawal, never one of each. The
wire carried the prefix twice in one UPDATE's NLRI or Withdrawn Routes, or
once in each of two consecutive UPDATEs. That is well formed: RFC 7606 §5.3
lists what makes the field incorrect, and a repeat is not among them. A
receiver applies it twice to the same effect (RFC 4271 §3.1). What the peer
held at the end, and the Adj-RIB-Out's record of what was sent, were right.

Tests:
`outbound_queue::tests::a_prefix_that_waited_is_offered_once` (both
families, both ways in); the outbound model's shrunk case as a fixed
sequence, `issue_700_a_prefix_is_not_pushed_twice_in_one_batch`; and a
property test of the set's contract against a plain model,
`a_window_offers_each_prefix_that_does_not_wait_once`. Each failed on the
lane before #694, and each has a negative control (`Mutant::LaneItemTwice`,
a second lane item in `offer_again`). The property test is the one that
finds this class: about 3% of its cases fail with the defect, while the
outbound model found it in none of 260,000 cases (CI's one hit was a rare
draw).
