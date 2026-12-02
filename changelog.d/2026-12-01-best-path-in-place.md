## 2026-12-01 (pathvector-rib: best-path selection compares candidates in place)

`LocRib::recompute_best` runs on every insert and withdrawal. It copied each
of the prefix's k candidate routes, `RareAttrs` box and community lists
included, into a fresh `AHashMap` before choosing among them, so a prefix
learned from k peers cost k deep copies per update and O(k²) over a
full-table load. A CPU profile of a four-peer load put `recompute_best` at
28% of the event loop.

`best_path::select_best_among` takes borrowed `(peer, route)` pairs;
`select_best_with_oracle` now delegates to it, and `recompute_best` passes
references into the candidate table. Selection is unchanged: `prefer` is a
total order, and the input order was already arbitrary (hash-map order).
New property tests: `prop_select_best_among_is_order_independent` (same
winner for ascending and descending input, equal to `select_best`) and
`prop_loc_rib_best_matches_select_best` (the Loc-RIB's winner after
inserting the candidates in either order equals `select_best` on them).
