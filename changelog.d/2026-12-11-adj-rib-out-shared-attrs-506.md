## 2026-12-11 (ironbgp-rib: an Adj-RIB-Out stores a prefix and a pointer to a shared attribute set — ADR-084, #506)

Each peer's Adj-RIB-Out stored every route by value, about 88 bytes for IPv4 plus the
table's spare capacity: at 2.9M originated routes with one attribute set it was the largest
single cost, about 129 bytes a route, and every further peer paid it again. Now an entry
is the prefix's NLRI and an `Arc` to an attribute set (every field of the route but the
NLRI), interned per table, in a table that grows a segment at a time (ADR-071) so that many
distinct sets never make one insert rehash them all, and counted per stored route. A set is freed when its last route
is withdrawn, replaced or evicted by iBGP split horizon, so the sets held never outnumber
the routes. What is stored, read back and sent is unchanged (RFC 4271 §3.2, §9.1.3, §9.2):
`get` now returns an owned copy equal to what was stored, `routes` yields copies, and
`contains` answers presence. `AsPath` derives `Hash`.

Measured with 2.9M originated /32s and one FRR peer (container lab, release builds, 3 runs
each): steady RSS 1,126 → 834 MiB, peak 1,166 → 849 MiB; a heap profile puts the
Adj-RIB-Out at 68 MiB, from 356. With two peers (2 runs each): steady 1,506 → 930 MiB, so
a further peer costs about 96 MiB instead of about 380. CPU time to send the table was
unchanged within the noise.

Tests: `routes_with_differing_attributes_stay_distinct` (one variant per field; negative
control: a key that ignores the MED), `the_attribute_sets_shrink_with_the_routes` (a model
of inserts, replacements, withdrawals and evictions; negative control: sets never freed),
`no_insert_moves_more_than_a_segment_of_sets` (negative control: the sets in one
`hashbrown` table), `every_way_out_frees_the_set`, `storing_a_route_over_itself_keeps_its_set`,
`a_cloned_table_counts_its_own_routes`, and a per-prefix budget in `memory_per_prefix`
that routes stored by value exceed.
