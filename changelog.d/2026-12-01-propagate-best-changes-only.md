## 2026-12-01 (pathvectord: an UPDATE propagates only the prefixes whose best route changed)

`on_route_update` handed every prefix named in the UPDATE to
`propagate_to_all_peers`, which made an Adj-RIB-Out decision for each
established peer, cloning the best route for `prepare_outbound` before the
export policy was consulted. A prefix whose best route had not changed
always came out `NoChange`, yet with k peers each loading a full table this
cost k decisions per received route, O(k²) per prefix.

RFC 4271 §9.2: "All newly installed routes and all newly unfeasible routes
for which there is no replacement route SHALL be advertised", and a speaker
"SHOULD NOT advertise a given feasible BGP route from its Adj-RIB-Out if it
would produce an UPDATE message containing the same BGP route as was
previously advertised". What a peer is sent depends only on the prefix's
best route, so only the prefixes whose `BestPathChange` is `Announced` or
`Withdrawn` are propagated now. `LocRib::insert` reports `Announced` when
the winner's own route is replaced, so new attributes from the same winner
are still sent.

Converge time on `loadtest` (i9-13900K; with the in-place best-path change):
2 loaders 4.99 → 4.70 s, 4 loaders 13.6 → 10.7 s, 8 loaders 41.2 → 31.6 s.

Test: `update_propagates_exactly_the_best_path_changes` drives three eBGP
peers through `on_route_update` with every MRAI window expired, and checks
what the third is sent: a new route, nothing for a losing candidate arriving
or leaving, the winner's changed ORIGIN, the replacement when the winner
leaves, and a withdrawal when the last candidate goes. It fails if
propagation is skipped.
