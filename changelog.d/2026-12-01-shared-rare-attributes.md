## 2026-12-01 (pathvector-rib, pathvectord: routes share their rare attributes)

A heap profile of a one-peer full-table load (1.13M routes) found about
half the heap in each route's `RareAttrs` (communities, large and extended
communities, CLUSTER_LIST, ORIGINATOR_ID, AGGREGATOR, OTC, unknown
attributes) and the lists inside it. Every prefix of an UPDATE built its own
copy, community by community, and the copy inserted into the Loc-RIB was
cloned again from the Adj-RIB-In's.

`Route::rare` is now `Option<Arc<RareAttrs>>`, shared like `as_path`. The
daemon builds one block per UPDATE (`RareAttrs::into_shared`) and gives it to
every IPv4 and IPv6 route of that UPDATE (`RouteBuilder::shared_rare`);
cloning a route into the Loc-RIB shares it too. Mutation is copy-on-write:
`Route::rare_mut` and the policy setters copy a shared block before changing
it, and clearing an already-empty list does not copy. `into_shared` returns
`None` when nothing is set, as the builder always has, so route equality is
unchanged.

Tests: `changing_shared_rare_attributes_copies_them` (a policy change or
`rare_mut` on one route leaves the routes sharing with it unchanged),
`clearing_an_empty_attribute_keeps_the_block_shared`,
`shared_rare_equals_built_rare`, `into_shared_is_none_exactly_when_nothing_is_set`,
and `routes_of_one_update_share_their_rare_attributes` (one UPDATE's routes,
in the Adj-RIB-In and the Loc-RIB, point at one block holding what it
carried).

`just mrt` (one peer): 604 MB RSS, was 1.24 GB; processing 2.06 → 1.42 s.
`loadtest --scenarios converge`: 2 loaders 4.16 → 3.21 s and 1.8 → 0.99 GB;
4 loaders 8.10 → 7.35 s and 3.3 → 1.7 GB; 8 loaders 21.8 → 19.8 s and
6.5 → 3.25 GB.
