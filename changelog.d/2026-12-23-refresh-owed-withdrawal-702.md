## 2026-12-23 (ironbgpd: a route withdrawn and back around a ROUTE-REFRESH is sent again — issue #702)

RFC 2918 §4: on a ROUTE-REFRESH, "the BGP speaker should re-advertise to that peer the
Adj-RIB-Out". A route the peer held, whose withdrawal was still waiting to be sent when the peer
asked, was not re-advertised if it came back before the withdrawal went: the pass that answers
visits only the routes there are, and the change back then settled as "the peer already holds it".
The peer's table was right, but a peer that asked because it had lost or re-filtered its copy did
not get that route.

While a ROUTE-REFRESH is unanswered, a change back to the route the peer holds is now sent, and
so is a later change back to a route set aside before the pass ended. This costs no work per route
at the request.

Found by the outbound model at 300,000 cases. Its case count can now be set with
`IRONBGP_OUTBOUND_MODEL_CASES`. The regression tests are the model's minimal case and the two sequences in the
issue; the negative control is `RefreshLetsChangesSettle`.
