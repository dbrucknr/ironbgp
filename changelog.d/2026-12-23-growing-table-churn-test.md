## 2026-12-23 (ironbgp-rib tests: the growing table's churn test always reaches a rebuild)

`churn_at_a_steady_size_rebuilds_in_place_and_never_splits` failed once in CI
with "no rebuild in place: the case was not reached". It relied on removals
leaving deleted slots, but `hashbrown` frees the slot of an entry that is not
in a long run of occupied ones, so whether the segment's room was ever used up
depended on the map's random hash seed: 74 of 1,000,000 seeds never got there.
The test now chooses its hashes so that every removal leaves a deleted slot.
The table itself was not at fault.
