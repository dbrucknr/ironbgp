## 2026-12-23 (ironbgp-bmp: self-originated routes in the pre-policy Adj-RIB-Out — issue #333)

A router fills in some attributes only when it sends an UPDATE, so in the pre-policy
Adj-RIB-Out a mandatory attribute it doesn't know yet is "either zero or [has] an empty
length", and the receiver "will treat zero or empty mandatory attributes as
self-originated" (RFC 8671 §5.2). The station read an empty `NEXT_HOP` or `ORIGIN` as a BGP
speaker would and withdrew the route, and an empty IPv6 next hop put the view out of sync.

In that view such a route is now kept, and marked with `peer_type` `Local`. The mark also
covers a zero next hop and an empty `AS_PATH`, which were already kept. It doesn't cover an
`ORIGIN` of zero, which is the known value IGP. Every other view, and every other error in
this one, is handled by RFC 7606 as before.
