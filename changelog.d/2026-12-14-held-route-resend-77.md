## 2026-12-14 (ironbgp-rib, ironbgpd: a change back to the route the peer holds sends nothing — issue #77)

RFC 4271 §9.2: "A BGP speaker SHOULD NOT advertise a given feasible BGP route from its
Adj-RIB-Out if it would produce an UPDATE message containing the same BGP route as was
previously advertised." When a peer held route A, route B was decided but still pending
(MRAI let it go and the session's queue was full), and the best route went back to A,
`apply_verdict` compared A with the pending B and the pump sent A again. The system
model test (#578) found it. Likewise, an announcement withdrawn before it was sent cost
a withdrawal of a route the peer never had.

The Adj-RIB-Out now knows what the peer holds (ADR-022 amendment). Each stored route
records whether the peer has been sent it, in a flag that fits in padding. A sent route
that is replaced or withdrawn is kept aside, as a pointer to its shared attribute set,
until the change goes out. A change back to it returns `InsertOutcome::Held` and is no
change. The pump builds what `AdjRibOut::owed` says (the stored route if unsent, else a
withdrawal if the peer holds a route, else nothing) and records each accepted UPDATE
(`AdjRibOut::sent`). A ROUTE-REFRESH still re-sends what the peer holds
(`AdjRibOut::resend`), and the export readback reads the same answer.

Tests: `adj_rib_out` unit tests and a property test against a model of the peer; the
system model's `coalesced_change_back_to_the_held_route_sends_nothing` (no longer
ignored, its tolerance removed) and `a_withdrawn_announcement_never_sent_sends_no_withdrawal`.
Negative control `OwedIgnoresPeer`.
