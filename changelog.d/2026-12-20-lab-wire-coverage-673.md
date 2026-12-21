## 2026-12-20 (ironbgp-lab: the judge checks every intermediate state on the wire for coverage gaps — #673, #607)

Every lab verdict judged end states, so the lab would have passed #673: a block replaced by
overlapping routes, make before break, lost its last covering route at the router for a moment
when ironbgpd sent the old route's withdrawal ahead of the new routes under a backlog.
`judge.wire.coverage.<family>` folds the session's UPDATEs in order and, after each withdrawal,
asks whether an address lost its last covering route although the controller's table covered it
since the route the router held was made: ADR-101's promise, derived from the ADR and
`management.proto`, not from the daemon. The table comes from the ledger alone, which now records
when each RPC was answered (`answered` entries; older ledgers are read by request order). The
new `replace` scenario replaces /24s and /48s by halves, 256 pieces, nested halves and quarters,
and by single calls, behind a large batch and then behind its withdrawal, and fails if no
replacement was made with its new routes still on their way.
