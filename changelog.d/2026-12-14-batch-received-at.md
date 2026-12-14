## 2026-12-14 (ironbgpd: an OriginateRoutes batch's routes share one received time)

Before this change, every route in an `OriginateRoutes` batch was stamped with
`received_at` at the moment it was parsed. A batch whose parsing crossed a
second boundary therefore carried two times. Its routes were alike in every
attribute, but they kept two attribute sets in each Adj-RIB-Out, because a
shared set includes `received_at` (ADR-084). This also made the ADR-025
counted-cost test fail now and then, reporting two sets per peer instead of
one.

A batch is received at one time, so every route in it is now stamped once,
with the time the batch is handled.

A regression test drives a batch across a second boundary on a test clock. It
checks that the batch keeps one set per peer and that every route carries the
batch's time. Its negative control stamps each route separately against the
same clock and expects two sets.
