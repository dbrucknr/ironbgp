## 2026-12-01 (pathvector-rib, pathvectord: one stored route for both the Adj-RIB-In and the Loc-RIB)

Every accepted route was stored twice: the Adj-RIB-In kept the route as
received and the Loc-RIB a copy made for import policy, equal to it whenever
policy changed nothing, which is most routes. Both tables now hold
`Arc<Route>`. After policy runs, `ImportDecision::share_if_unchanged`
replaces an accepted route that equals the received one in every field with
the Adj-RIB-In's own `Arc`, on arrival and on re-evaluation (soft
reconfiguration, RPKI and BLACKHOLE-agreement changes, Graceful Restart). A
route policy changed is stored separately, so the Adj-RIB-In still holds
exactly what was received (RFC 4271 §3.2, "unprocessed routing
information"). Stored routes are never changed in place while shared:
`AdjRibIn::mark_all_stale` copies before marking (RFC 4724 §4.2), and the
canonical-NLRI rewrite in both `insert`s copies only when it changes
something.

`AdjRibIn::insert` and `LocRib::insert` take `impl Into<Arc<Route>>`, so
callers passing a `Route` are unchanged. **Source-breaking:**
`AdjRibIn::insert` / `withdraw` now return `Option<Arc<Route>>` (use
`.as_deref()`), and with the earlier `RareAttrs` change, `Route::rare` is
`Option<Arc<RareAttrs>>` — write through `rare_mut()` or
`RouteBuilder::shared_rare` (which replaces any rare attributes built
before). Branches touching these should be compiled and tested against the
combined merge result, not only on their own. New: `AdjRibIn::get_shared`,
`AdjRibIn::shared_routes`.

Tests: `unchanged_route_is_stored_once_for_both_tables`,
`policy_change_is_not_shared_with_the_adj_rib_in` (Loc-RIB has the policy's
LOCAL_PREF, the Adj-RIB-In none), `reapplied_unchanged_route_is_stored_once`,
`mark_all_stale_does_not_change_a_shared_route`. `just equivalence` against
`main`: identical in every phase on a full RIPE RIS table and, with
`--observer`, in what a peer is sent.

`just mrt`: 604 → 475 MB RSS. `loadtest --scenarios converge`: 4 loaders
1.7 → 1.22 GB; 8 loaders 3.25 → 2.21 GB and 19.8 → 16.9 s.
