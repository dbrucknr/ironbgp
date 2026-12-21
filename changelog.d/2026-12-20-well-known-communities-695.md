## 2026-12-20 (ironbgpd: originated routes are sent with NO_EXPORT, NO_ADVERTISE and NO_EXPORT_SUBCONFED — issue #695)

A route the controller originated with NO_EXPORT (65535:65281),
NO_ADVERTISE (65535:65282) or NO_EXPORT_SUBCONFED (65535:65283) was never
sent to an eBGP router (and, with NO_ADVERTISE, to no peer at all), and a
well-known community a peer's export policy added kept the route from that
peer. A remotely triggered blackhole tagged NO_EXPORT, so that the router
uses it and passes it no further, therefore never reached the router.
`finish_export` applied RFC 1997's check after export policy, to every route.

RFC 1997 defines each of the three for "All routes received carrying a
communities attribute containing this value", and its "Operation" section
lets a speaker append or modify communities when propagating a route. RFC
7999 §3.2 has the receiving network add NO_EXPORT or NO_ADVERTISE. Now:

- an originated route is sent with these communities intact, to every kind
  of peer; the receiving router applies them;
- a received route carrying one is still kept from the peers RFC 1997 names,
  judged on its Loc-RIB communities **before** export policy, so an export
  policy that removes the community no longer lets the route out (it did
  before);
- a community export policy adds travels with the route and does not
  suppress it.

The send path, its walks, the export readback (`GetExportStatus`) and the
`EXACT` origination check all decide through `finish_export`, so they agree.
An `EXACT` origination carrying NO_EXPORT toward an eBGP peer that rewrites
the next hop is now refused like any other, since the route would be sent.

Tests: `outbound_well_known_tests.rs` (every source, community, export
policy edit and peer type in both families, read off the encoded UPDATE,
against a table written from RFC 1997; the withdrawal or announcement when
eligibility changes), `well_known_communities_readback_agrees_with_the_wire`,
`an_exact_origination_with_no_export_is_judged_on_its_next_hop`, and the
readback model, which now expects originated NO_EXPORT routes to be sent.
Negative controls `OriginatedWellKnownSuppressed` and
`WellKnownJudgedAfterPolicy`. The RFC 8642 claim in the old test comment
and in `crates/ironbgpd/RFC.md` is corrected: RFC 8642 concerns which
communities a "set" directive removes, not when the check is made.
