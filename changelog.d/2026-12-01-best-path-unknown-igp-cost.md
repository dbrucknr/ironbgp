## 2026-12-01 (pathvector-rib: an unknown IGP cost skips step (e) for every contender, not pairwise — issue #72)

Behaviour change, RFC 4271 §9.1.2.2 (e): "If the NEXT_HOP hop for a route is
reachable, but no cost can be determined, then this step should be skipped
(equivalently, consider all routes to have equal costs)." The comparison
skipped the cost step only for the pairs that involved a route of unknown
cost and compared the rest by cost, so the order could be cyclic: A (cost
100, BGP ID 1) lost to B (cost 10, ID 3) on cost, B to C (unknown cost, ID 2)
on identifier, and C to A on identifier. Which route won then depended on the
order candidates were visited — a hash map's order before this branch, the
Loc-RIB's candidate list on it. Found in review of #324; present on `main`.

`select_best_among` now finds the routes still under consideration when
(e) is reached, by elimination over the whole set as §9.1.2.2 describes
(`LOCAL_PREF`, (a), (b), (c) within each neighboring AS, (d)), and skips the
cost step for every comparison if any of them has an unknown cost. A route
eliminated earlier does not count. Unchanged when every cost is known, or
when none is (`AlwaysReachable`, non-Linux), which covers the full-table
equivalence runs.

Tests: `issue_72_acceptance_selects_c_in_every_order_and_grouping` (#72's
three routes select C in every order, within one neighboring AS and across
groups), `unknown_cost_among_contenders_skips_the_cost_step_for_all` (A wins in
all six orders; with the pairwise rule three different routes win),
`unknown_cost_of_an_eliminated_route_does_not_skip_the_cost_step`,
`known_costs_still_decide_at_step_8`, and
`prop_selection_is_order_independent_with_mixed_costs` (every permutation of
two to four candidates; fails within a few hundred cases with the pairwise
rule, and its shrunk counterexample is kept in `proptest-regressions`).
