## 2026-12-02 (pathvectord, pathvector-rib, pathvector-client, pathvector: the next hop given to OriginateRoute — issue #280, ADR-010)

`OriginateRoute` took a `next_hop` and the daemon replaced it with its own address toward every
eBGP peer, as RFC 4271 §5.1.3 says to by default, while the call returned success and nothing said
so. Under IPv6 it ignored the next hop altogether, and BIRD rejects `::` from an iBGP peer.

The default is unchanged. Now:

- **A per-peer, per-family setting**, `originated_next_hop_v4` / `originated_next_hop_v6` =
  `"rewrite"` (default) or `"preserve"`, in the config file, on `AddPeer` and in `GetPeer`. A
  preserving peer is sent a route the daemon originated with the next hop it was given, whatever
  the peer's type and `next_hop_self`, and an eBGP peer so set needs no `local_ipv6`. Preserve is a
  configured deviation, not something the RFC authorises: §5.1.3 allows a third-party next hop
  toward an eBGP peer only when the peer shares a subnet with it, which the daemon does not know and
  does not check. "A route originated by a BGP speaker SHALL NOT be advertised to a peer using an
  address of that peer as NEXT_HOP" still holds under it. Routes learned from peers are untouched.
- **`next_hop_requirement`** on `OriginateRoute`: `EXPORT_POLICY` (default) or `EXACT`. An exact
  request that any established peer, among those export policy lets receive the route, would not be
  sent exactly that next hop is refused with `FAILED_PRECONDITION` naming the peers, before anything
  is committed; `OriginateRoutes` refuses the whole batch. A session that comes up later, or an
  export policy changed later, is never sent a different next hop for such a route: it is withheld,
  with a warning. A successful call therefore never means a different next hop was advertised for
  an exact route.
- **The next hop actually advertised** is returned by `OriginateRoute` and `OriginateRoutes` (per
  prefix) and listed by `ListOriginatedRoutes` (`Route.advertised_next_hops`, `next_hop_required`),
  read back from each peer's Adj-RIB-Out.
- **`OriginateRoutes` refuses conflicting duplicates**: two entries for the same prefix (host bits
  ignored, both families) with different routes fail the batch with `INVALID_ARGUMENT` before
  anything is committed, so a later entry can no longer replace an earlier, already-validated
  `EXACT` one. Identical repeats are accepted as one route.
- **Feature negotiation**: a new read-only `DaemonService.GetFeatures` RPC lists the request
  behaviours the daemon implements. proto3 has an older daemon ignore fields it does not know and
  report success, so `pathvector-client` asks first and does not send an `EXACT` origination
  (single or batch) or an `AddPeer` with a `preserve` setting to a daemon that does not list the
  feature (or answers `UNIMPLEMENTED`): it returns the new `ClientError::Unsupported` instead.
  Default requests go to older daemons as before.
- **`OriginateRoutes` refuses conflicting duplicates**: two entries for the same prefix (host bits
  ignored, both families) with different routes fail the batch with `INVALID_ARGUMENT` before
  anything is committed, so a later entry can no longer replace an earlier, already-validated
  `EXACT` one. Identical repeats are accepted as one route.
- **Feature negotiation**: a new read-only `DaemonService.GetFeatures` RPC lists the request
  behaviours the daemon implements. proto3 has an older daemon ignore fields it does not know and
  report success, so `pathvector-client` asks first and does not send an `EXACT` origination
  (single or batch) or an `AddPeer` with a `preserve` setting to a daemon that does not list the
  feature (or answers `UNIMPLEMENTED`): it returns the new `ClientError::Unsupported` instead.
  Default requests go to older daemons as before.
- **What success and `advertised_next_hops` mean** (ADR-010 item 6): a successful origination
  acknowledges local acceptance only, not that any peer received or installed the route, and
  `advertised_next_hops` is a per-prefix observation of the Adj-RIB-Out, not a delivery receipt (an
  entry can be a better learned path, or an earlier advertisement while MRAI holds a newer one
  back). Documented in the proto, the client and the READMEs; the per-peer eligible / queued / sent
  / suppressed status the ADR asks for is not implemented.
- IPv6: the requested next hop is honoured toward iBGP and confederation peers and toward eBGP
  peers set to preserve; an IPv6 exact request must name an address.
- `pathvector-client`: `OriginatedNextHop`, `NextHopRequirement`, `AdvertisedNextHop`;
  `originate_route` returns the advertised next hops and `originate_routes` an
  `OriginateRoutesOutcome` (**breaking** for the `DaemonClient` trait). CLI: `peer add
  --originated-next-hop-v4/-v6`, `route originate --exact-next-hop`, and the next hops printed by
  `route originate`, `route list-originated` and the detail views.
- Black holes: prefer the RFC 7999 community; signalling by next hop stays supported (documented).

Tests: RFC-derived unit tests for both families in `pathvector-rib` and
`daemon/originated_next_hop_setting_tests.rs` (default, preserve, SHALL NOT, learned routes, exact
refusal and its all-or-nothing batch, withholding for a later session and policy), and
`pathvectord/tests/originated_next_hop.rs`, which asserts the NEXT_HOP a mock peer receives from the
real daemon for eBGP (preserve; the SHALL NOT case; an exact request) and iBGP. `RFC_AUDIT.md`'s
row recording the unconditional rewrite as a deliberate default is updated. Not done: the shared-
subnet condition is not enforced (the daemon does not know its peers' subnets, [#351](https://github.com/dbrucknr/pathvector/issues/351)).
