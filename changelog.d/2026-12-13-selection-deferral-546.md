## 2026-12-13 (ironbgpd: the restarting speaker defers route selection — issue #546)

RFC 4724 §4.1: the Restarting Speaker "MUST defer route selection for an address
family until it either (a) receives the End-of-RIB marker from all its peers [...]
or (b) the Selection_Deferral_Timer [...] has expired", and "prior to route
selection, the speaker has no routes to advertise to its peers and no routes to
update the forwarding state." `selection_deferral_time` deferred advertisement only,
after BIRD, so the Loc-RIB and the FIB changed with every UPDATE of a partial view
(#544 F4).

Now, while a family is deferred, peers' routes wait in their Adj-RIBs-In: nothing
reaches the Loc-RIB, the FIB or another peer. Locally originated routes enter the
Loc-RIB but are neither programmed nor advertised. At release (End-of-RIB from every
GR peer, or the timer) the family is selected in prefix order, at most 4096 prefixes
or 2 ms per hold of the state lock, the FIB follows each prefix's final state, and
then the table and End-of-RIB go to every peer as before. ADR-089 records the
decision and retires the export-only scope. Nothing changes with
`selection_deferral_time = 0`, the default.

Tests: `daemon/deferred_selection_tests.rs` (release at End-of-RIB and at the timer,
negative controls `SelectionNotDeferred`, `ForwardingNotHeld`, `SelectionInOneHold`,
a peer lost, a withdrawal and a second restart during deferral, a full-table release
in bounded holds, and the property test `deferred_selection_matches_the_model`);
the e2e `selection_deferral.rs` now checks that the route is received but not
selected before release; two GoBGP tests in `tests/gr_restart_gobgp.rs`.
