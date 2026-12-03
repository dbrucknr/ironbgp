## 2026-12-01 (pathvector-rib: best-path documentation cites the clauses it implements)

Documentation only; selection is unchanged.

`best_path`'s decision table and step comments cited "RFC 4271 §9.1 steps
3/7, 8, 9" and "§9.1.2.2 step 6/8". RFC 4271 has no numbered steps there:
§9.1.2.2 letters its tie-breakers (a)–(g), and the numbers were the crate's
own. The table now lists the steps in the order applied (it had the source
type second, ahead of AS path length) with a source column, and each comment
cites the lettered clause.

Two steps have no RFC 4271 basis and now say so: preferring locally
originated routes (local policy, which §9.1.1 leaves to the implementation)
and step 9, "oldest eBGP route", inserted between (e) and (f) although
§9.1.2.2 says "The criteria MUST be applied in the order specified". RFC 5004
§3 is the nearest standard and keeps the existing best path instead, with
exceptions. Whether to keep, replace or drop step 9 is recorded in `TODO.md`
as a decision to make; seven test comments that called the peer-address
tie-breaker "step 10" now say step 11. The stale note that steps 1 and 8
need FIB data the RIB lacks is replaced: `select_best_with_oracle` implements
both. `TODO.md` also gains the 2026-12-01 profiling results and the open
items they found.
