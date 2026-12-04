## 2026-12-03 (pathvectord, pathvector-rib: originated routes share equal attribute sets — ADR-025, related to #281)

Every originated route had its own copy of its communities and other rare
attributes, about 208 bytes per route, even when all of them were equal: about
595 MiB at 3M routes. `DaemonState` now interns them through a new
`RareAttrsInterner` (`pathvector-rib`), so originated routes with equal
attributes share one allocation. `RareAttrs` derives `Eq` and `Hash`
(`UnknownAttribute` gains `Hash`), so only routes equal in every field share
one. Unused sets are swept after origination and withdrawal batches, so the
interner stays bounded under churn. Received routes are unchanged.

Nothing a peer is sent changes. A golden of the UPDATE bytes for a fixed set
of originations, toward a four-octet eBGP, a two-octet eBGP and an iBGP peer,
was recorded before the change and still matches. New tests show that equal
sets share one allocation and that sets differing in any field (each one,
including list order and the unsent `next_hop_required`) are never merged.
They also show that replaced and withdrawn sets are freed, and that churn
through many distinct sets stays bounded and ends empty.
Disabling the sweep, merging on communities alone, or not interning each
fails them.
