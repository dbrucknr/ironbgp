## 2026-12-14 (ironbgp-rib: an insert or a withdrawal searches the Loc-RIB's prefix table once — issue #522)

`LocRib::insert` looked a prefix up to find or make its entry, found it again to
get it mutably, looked it up once more to run selection, and once more to clone the
winner for an announcement: four searches of a table as large as the Loc-RIB for a
prefix it already held. A withdrawal searched up to three times. Selection and the
change it reports now run on the entry already found, and
`GrowingMap::get_or_insert_with` finds or makes the entry with one search (the new
`GrowingTable::position` and `at_mut`). Behavior is unchanged.

On a scaled-down inbound workload (four eBGP peers each announcing 200,000 /24s in
UPDATEs of eight prefixes; the ignored test
`daemon::tests::import_workload::import_workload`), user-space instructions fell
from 13.470G to 13.368G (−0.75%; three interleaved runs each, spread under 0.03%).

Tests: `an_insert_or_a_withdrawal_searches_the_prefix_table_once`, with its control
`the_search_count_fails_when_the_prefix_is_looked_up_again` (mutant
`PrefixLookedUpAgain`, the code before), and the proptest
`the_loc_rib_behaves_as_with_the_extra_lookups` comparing every change, winner and
size against it.
