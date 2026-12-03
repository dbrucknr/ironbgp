## 2026-12-02 (pathvectord, pathvector-rib, pathvector-client, pathvector: the next hop given to OriginateRoute — issue #280, ADR-018 in DECISIONS.md)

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
  export policy changed later, is never sent this originated route with a different next hop: it is
  withheld, with a warning. A successful call therefore never means this route was advertised with a
  different next hop. EXACT constrains exports of this locally originated route only: it does not
  constrain a competing learned route for the same prefix, and it does not require this route to
  win best-path selection (where a learned route is selected, peers are sent that route, with its
  own next hop).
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
- **What success and `advertised_next_hops` mean**: a successful origination
  acknowledges local acceptance only, not that any peer received or installed the route, and
  `advertised_next_hops` is a per-prefix observation of the Adj-RIB-Out, not a delivery receipt (an
  entry can be a better learned path, or an earlier advertisement while MRAI holds a newer one
  back). Documented in the proto, the client and the READMEs; the per-peer eligible / queued / sent
  / suppressed status that ADR-018 item 6 asks for is **not implemented**; it is tracked in
  [#359](https://github.com/dbrucknr/pathvector/issues/359), and ADR-018 is partially implemented
  until then.
- IPv6: the requested next hop is honoured toward iBGP and confederation peers and toward eBGP
  peers set to preserve; an IPv6 exact request must name an address.
- `pathvector-client`: `OriginatedNextHop`, `NextHopRequirement`, `AdvertisedNextHop`;
  `originate_route` returns the advertised next hops and `originate_routes` an
  `OriginateRoutesOutcome` (**breaking**; see the migration note below). CLI: `peer add
  --originated-next-hop-v4/-v6`, `route originate --exact-next-hop`, and the next hops printed by
  `route originate`, `route list-originated` and the detail views.
- Black holes: prefer the RFC 7999 community; signalling by next hop stays supported (documented).

**Migration (`pathvector-client`, source-breaking).** The new error variant, the changed
origination return types and the new request fields are one coordinated breaking change to the
client API; `pathvector-client` 0.1.0 is published on crates.io, so this ships as **0.2.0**, not a
0.1.x patch.

- `ClientError` gains `Unsupported(&'static str)`. An exhaustive `match` on `ClientError` needs a
  new arm. It means the request was refused locally, before anything was sent, because the daemon
  does not implement the feature; it is not a remote RPC failure.
- `PathvectorClient::originate_route` and `DaemonClient::originate_route` return
  `Vec<AdvertisedNextHop>` instead of `()`; `originate_routes` returns `OriginateRoutesOutcome`
  instead of `u32` (the count is `outcome.count`). Custom `DaemonClient` implementations must change
  both method signatures, and callers that bound or discard the old result may need updating.
- New public fields on structs that are not `#[non_exhaustive]`, so struct literals must set them:
  `OriginateRouteParams::next_hop_requirement` (`NextHopRequirement::ExportPolicy` keeps the old
  behaviour), `AddPeerParams::originated_next_hop_v4` / `_v6` (`OriginatedNextHop::Rewrite` keeps
  the old behaviour), and, for code that builds them (test doubles, say),
  `PeerState::originated_next_hop_v4` / `_v6` and `Route::advertised_next_hops` /
  `next_hop_required`.
- `PathvectorClient` gains an inherent `add_peer`, which the `DaemonClient` implementation calls,
  so both run the same feature check. Code calling `add_peer` through the trait is unaffected.

Tests: RFC-derived unit tests for both families in `pathvector-rib` and
`daemon/originated_next_hop_setting_tests.rs` (25 tests: default, preserve, SHALL NOT, learned routes, exact
refusal and its all-or-nothing batch, conflicting duplicates, withholding for a later session and
policy, and, for IPv4 and IPv6, that EXACT does not bind an iBGP-learned route that wins on
LOCAL_PREF: it is exported as usual, the readback shows its next hop, and only once it is withdrawn
is the originated route sent, exactly, to compatible peers and withheld from a rewriting one), and
`pathvectord/tests/originated_next_hop.rs`, which asserts the NEXT_HOP a mock peer receives from the
real daemon for eBGP (preserve; the SHALL NOT case; an exact request) and iBGP. `RFC_AUDIT.md`'s
row recording the unconditional rewrite as a deliberate default is updated. Not done: the shared-
subnet condition is not enforced (the daemon does not know its peers' subnets, [#351](https://github.com/dbrucknr/pathvector/issues/351));
the per-peer readback of ADR-018 item 6 ([#359](https://github.com/dbrucknr/pathvector/issues/359));
and IPv4 and IPv6 runs against an established receiving router (FRR, BIRD), recorded in
`PRODUCTION_READINESS.md`. #280 stays open until those are recorded.
