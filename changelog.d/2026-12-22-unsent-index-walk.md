## 2026-12-22 (ironbgpd: a full-table walk no longer puts every prefix through the unsent index — issue #706)

ADR-101 (#674) put every announcement a walk found owed into `UnsentIndex` at its visit and
took it out again when it was sent. A quiet-machine profile at 3M IPv4 routes showed that upkeep
at 9–10% of a full-table send's samples, and the advertise and reset phases used about 26% more
CPU than before. A walk's visit now only notes the prefix, with its place in the pending set
(`overlap::Unsent`); every reader of the index, and every change to it other than the removal
of a sent prefix, first puts in the notes still pending. So each reader sees the index it saw
before, and ADR-101's rules and proof are unchanged, while a prefix that is sent before anything
asks never enters the trie. The notes are bounded (`NOTED_MOST`); past it they go into the index.
New tests: `no_gap_when_the_old_route_is_withdrawn_while_the_walk_has_the_new_one_pending`,
the counted-cost test `a_walk_that_nothing_overlaps_leaves_the_index_alone`,
`the_notes_of_a_walk_are_bounded` and two unit tests of the notes; negative controls
`WalkedLeftOut` (also in the system model), `WalkedNotBounded` and `WalkedIndexedAtOnce`.
The CPU effect is to be measured on a quiet machine.
