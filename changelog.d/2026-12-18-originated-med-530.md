## 2026-12-18 (ironbgpd: a MED on an originated route is sent to eBGP peers — issue #530)

**This changes what is sent to peers.** If you already set `med` on
`OriginateRoute` or `OriginateRoutes` (or `ironbgp route originate --med`),
your eBGP peers start receiving it after the upgrade, and it can change which
link they choose into your AS. To keep sending none, stop setting `med`.
Nothing changes if you don't set it.

Until now the daemon accepted `med` and removed it toward every eBGP peer
without saying so. RFC 4271 §5.1.4 bars only a MED "received from a neighboring
AS" from being "propagated to other neighboring ASes". A MED set on a route
originated here is not one of those, so it is now sent, 0 included (0 and no MED
are different on the wire). A change to nothing but the MED is sent too.

Routes that share an UPDATE must have the same attributes, so originated routes
with different MEDs now go to an eBGP peer in separate UPDATEs. A controller
that gives every route its own MED sends one UPDATE a route.
A large backlog of such routes costs the daemon more to send than a backlog that
shares attributes, as it already did for iBGP peers.

A MED on a learned route is still never sent to an eBGP peer. That includes a
route learned over iBGP or from a confederation member, since that router may
have received the MED from another AS, and a MED that policy sets on a learned
route. iBGP and confederation peers are sent every MED, as before.

The removal now happens before the route is stored in the Adj-RIB-Out, not when
the UPDATE is built. So when only a learned route's MED changes, an eBGP peer is
no longer sent an UPDATE identical to the last one (RFC 4271 §9.2).

The lab judge and the soak harness now expect the originated MED at the router.
The judge's `--med-to-ebgp` option is gone: what it asked for is the behaviour.

Tests: `outbound::med_egress_tests` (bytes sent, every source by every kind of
peer, both families, with a property test and two negative controls),
`daemon::originated_med_tests` (from the RPC to each peer's UPDATEs), and the
e2e test `originated_med.rs` (the MED as GoBGP holds it).
