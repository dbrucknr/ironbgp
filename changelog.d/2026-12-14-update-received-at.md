## 2026-12-14 (ironbgpd, ironbgp-rib: a received UPDATE's routes share one received time)

Every route decoded from a received UPDATE used to be stamped with
`received_at` at the moment it was built. An UPDATE decoded across a second
boundary therefore carried two times. Its routes were alike in every
attribute, but they kept two attribute sets in every Adj-RIB-Out, because a
shared set includes `received_at` (ADR-084).

An UPDATE is received at one time. `process_update` now reads the clock once
and stamps every route of the UPDATE with that time, using the new
`RouteBuilder::received_with_shared_as_path` in ironbgp-rib. This also removes
a clock read per route.

A regression test drives an UPDATE across a second boundary on a test clock.
It checks that the UPDATE keeps one set and that its routes carry the
UPDATE's time. The negative control stamps each route separately and gets two
sets.
