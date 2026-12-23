use std::{
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
};

use ironbgp_types::{AsPath, Asn, Community, NextHop, PeerType};

use crate::mutants::{Mutant, active};
use crate::{Route, RouteRef, Staleness, next_hop::NextHopTreatment};

/// Returns `true` if `communities` carries an RFC 1997 well-known community
/// that forbids advertising the route to a peer of `peer_type`.
///
/// RFC 1997 applies each rule to "All routes received carrying a communities
/// attribute containing this value". Call it with the communities a
/// *received* route has in the Loc-RIB, before export policy: a route this
/// speaker originated is not restricted, and a community export policy adds
/// travels with the route rather than suppressing it (ironbgpd's
/// `received_restriction_applies`, #695).
///
/// - `NO_ADVERTISE`: "MUST NOT be advertised to other BGP peers" — blocks
///   every peer, internal or external.
/// - `NO_EXPORT`: "MUST NOT be advertised outside a BGP confederation
///   boundary (a stand-alone autonomous system that is not part of a
///   confederation should be considered a confederation itself)" — blocks
///   only genuinely external (`External`) peers. A confederation-member
///   (`ConfedMember`, RFC 5065) peer is, by definition, still inside the
///   confederation boundary, so `NO_EXPORT` does NOT block it.
/// - `NO_EXPORT_SUBCONFED`: "MUST NOT be advertised to external BGP peers
///   (this includes peers in other members autonomous systems inside a BGP
///   confederation)" — explicitly blocks both `External` and `ConfedMember`.
#[must_use]
pub fn is_export_suppressed(communities: &[Community], peer_type: PeerType) -> bool {
    communities.iter().any(|c| {
        c.is_no_advertise()
            || (c.is_no_export() && peer_type == PeerType::External)
            || (c.is_no_export_subconfed()
                && matches!(peer_type, PeerType::External | PeerType::ConfedMember))
    })
}

/// The `AS_PATH` sent to an external peer for a route with `path`: its
/// confederation segments removed (RFC 5065 §5.3) and `public_as` prepended
/// (RFC 4271 §5.1.2).
///
/// The last path made on this thread is kept, with the path and AS it was
/// made from, and given again for an equal path and the same AS: a table
/// exported to an external peer is mostly runs of routes with one path (an
/// origination batch, a peer's UPDATE), and making it again for each route
/// was about four allocations a route a peer (#509). Holding the input keeps
/// its allocation alive, so a pointer match can never be a new path at a
/// reused address; the value is compared after the pointer, as `Arc`'s `==`
/// does. One entry, so there is nothing to evict.
fn ebgp_as_path(path: &Arc<AsPath>, public_as: u32) -> Arc<AsPath> {
    type Made = Option<(Arc<AsPath>, u32, Arc<AsPath>)>;
    thread_local! {
        static LAST: std::cell::RefCell<Made> = const { std::cell::RefCell::new(None) };
    }
    LAST.with(|last| {
        let mut last = last.borrow_mut();
        if let Some((from, asn, made)) = &*last
            && *asn == public_as
            && from == path
            && !active(Mutant::EbgpPathEveryRoute)
        {
            return Arc::clone(made);
        }
        let mut made = path.strip_confed_segments();
        made.prepend(Asn::new(public_as));
        let made = Arc::new(made);
        #[cfg(test)]
        paths_made::add();
        *last = Some((Arc::clone(path), public_as, Arc::clone(&made)));
        made
    })
}

/// How many eBGP paths [`ebgp_as_path`] made on this thread, for the
/// counted-cost test.
#[cfg(test)]
pub(crate) mod paths_made {
    thread_local! {
        static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn add() {
        COUNT.with(|c| c.set(c.get() + 1));
    }

    /// The count since the last call.
    pub(crate) fn take() -> usize {
        COUNT.with(|c| c.replace(0))
    }
}

/// Applies eBGP outbound transforms to a route clone before insertion into
/// `AdjRibOut` or serialisation into an UPDATE message:
///
/// - `External`: strip confederation segments (RFC 5065 §4.1(c) — before
///   prepending, not after; see the `ConfedMember` branch's doc comment for
///   why this order matters), then prepend `public_as` to `AS_PATH` (RFC
///   4271 §9.2.1.2). Rewrite `NEXT_HOP` to `local_next_hop`, except for a
///   route this speaker originated toward a session whose
///   [`OriginatedNextHop`](crate::next_hop::OriginatedNextHop) is `Preserve`.
///   Strip `LOCAL_PREF` (RFC 4271 §5.1.5 — must not be sent to eBGP peers).
/// - `ConfedMember` (RFC 5065 §4.1(b)): prepend `local_as` (the Member-AS
///   Number, not `public_as`) into a `ConfedSequence` segment instead of
///   `AS_PATH`'s public `Sequence`. `NEXT_HOP` is left unchanged by default
///   (§5.1) — only rewritten when `next_hop_self`, same as `Internal`.
///   `LOCAL_PREF` is preserved (§5.2 removes the eBGP-only restriction).
/// - `Internal`/`Local`: unchanged, except `NEXT_HOP` is rewritten to
///   `local_next_hop` when `next_hop_self` is true — required when a route
///   reflector sits between iBGP clients that cannot reach the original
///   eBGP next-hop directly.
///
/// `treatment` carries `next_hop_self` and the originated-route setting
/// ([`NextHopTreatment`]); a bare `bool` means `next_hop_self` alone. A route
/// originated here under `Preserve` keeps its `NEXT_HOP` for every `peer_type`,
/// `next_hop_self` included. RFC 4271 §5.1.3's `SHALL NOT` (a peer's own
/// address as the next hop of an originated route) is not applied here: the
/// caller applies it to what this returns.
///
/// For every `peer_type`, [`Route::staleness`] is reset to
/// [`Staleness::Fresh`]: staleness is local Graceful Restart state, not a
/// path attribute, so it is never part of what is advertised. Without this,
/// marking a selected route stale (RFC 4724 §4.2) would make the outbound
/// copy differ from the one already in `AdjRibOut` and re-send an identical
/// UPDATE to every peer — the churn RFC 9494 §1 says conventional GR avoids
/// ("resolved in favor of not advertising").
///
/// `local_as` is this daemon's own (possibly private) Member-AS Number;
/// `public_as` is the AS number advertised to genuine external peers —
/// the confederation identifier when confederations are configured, or
/// `local_as` again when they are not. Callers resolve which value is
/// which; this function does not know whether a confederation is
/// configured.
#[must_use]
pub fn prepare_outbound(
    route: Route<Ipv4Addr>,
    peer_type: PeerType,
    local_as: u32,
    public_as: u32,
    local_next_hop: Ipv4Addr,
    treatment: impl Into<NextHopTreatment>,
) -> Route<Ipv4Addr> {
    prepare_outbound_own(
        route,
        peer_type,
        local_as,
        public_as,
        Some(local_next_hop),
        treatment,
    )
}

/// Whether [`prepare_outbound`] puts this speaker's own address in the
/// `NEXT_HOP` of `route` toward a `peer_type` peer: always toward an external
/// peer, and under `next_hop_self` toward the others, unless `treatment`
/// keeps an originated route's next hop.
#[must_use]
pub fn needs_own_next_hop_v4(
    route: RouteRef<'_, Ipv4Addr>,
    peer_type: PeerType,
    treatment: impl Into<NextHopTreatment>,
) -> bool {
    let treatment = treatment.into();
    let keeps_next_hop = treatment.keeps_next_hop(route.peer_type()) && route.next_hop().is_some();
    !keeps_next_hop && (peer_type == PeerType::External || treatment.next_hop_self())
}

/// [`prepare_outbound`] with this speaker's own address optional. When
/// `local_next_hop` is `None` and [`needs_own_next_hop_v4`] holds, the
/// `NEXT_HOP` is left as it was: the caller must not send such a route (RFC
/// 4271 §6.3 wants "a valid IP host address", and the one it has is not ours
/// to give this peer).
#[must_use]
pub fn prepare_outbound_own(
    mut route: Route<Ipv4Addr>,
    peer_type: PeerType,
    local_as: u32,
    public_as: u32,
    local_next_hop: Option<Ipv4Addr>,
    treatment: impl Into<NextHopTreatment>,
) -> Route<Ipv4Addr> {
    let treatment = treatment.into();
    let rewrite = needs_own_next_hop_v4(route.view(), peer_type, treatment);
    route.staleness = Staleness::Fresh;
    match peer_type {
        PeerType::External => {
            route.as_path = ebgp_as_path(&route.as_path, public_as);
            route.local_pref = None;
        }
        PeerType::ConfedMember => {
            Arc::make_mut(&mut route.as_path).prepend_confed(Asn::new(local_as));
        }
        PeerType::Internal | PeerType::Local => {}
    }
    if rewrite && let Some(address) = local_next_hop {
        route.next_hop = Some(NextHop::V4(address));
    }
    route
}

/// Applies eBGP outbound transforms to an IPv6 route clone. See
/// [`prepare_outbound`] for the full per-`peer_type` behavior (including
/// resetting [`Route::staleness`]) — this is the same logic against
/// `Ipv6Addr` `NEXT_HOP`s (RFC 4760 §4.3).
///
/// A route with no `NEXT_HOP` is one this speaker originated with itself as
/// the next hop, so every peer type is given `local_ipv6` (RFC 4271 §5.1.3).
///
/// When `local_ipv6` is `None`, `NEXT_HOP` rewrites are skipped entirely;
/// callers are responsible for suppressing the route outbound if the peer
/// cannot reach the original next-hop, or if there is still no next-hop at
/// all (`MP_REACH_NLRI` must not carry `::` in its place).
#[must_use]
pub fn prepare_outbound_v6(
    mut route: Route<Ipv6Addr>,
    peer_type: PeerType,
    local_as: u32,
    public_as: u32,
    local_ipv6: Option<Ipv6Addr>,
    treatment: impl Into<NextHopTreatment>,
) -> Route<Ipv6Addr> {
    let treatment = treatment.into();
    let keeps_next_hop = treatment.keeps_next_hop(route.peer_type) && route.next_hop.is_some();
    route.staleness = Staleness::Fresh;
    match peer_type {
        PeerType::External => {
            route.as_path = ebgp_as_path(&route.as_path, public_as);
            if !keeps_next_hop && let Some(addr) = local_ipv6 {
                route.next_hop = Some(NextHop::V6(addr));
            }
            route.local_pref = None;
        }
        PeerType::ConfedMember => {
            Arc::make_mut(&mut route.as_path).prepend_confed(Asn::new(local_as));
            if ((treatment.next_hop_self() && !keeps_next_hop) || route.next_hop.is_none())
                && let Some(addr) = local_ipv6
            {
                route.next_hop = Some(NextHop::V6(addr));
            }
        }
        PeerType::Internal | PeerType::Local => {
            if ((treatment.next_hop_self() && !keeps_next_hop) || route.next_hop.is_none())
                && let Some(addr) = local_ipv6
            {
                route.next_hop = Some(NextHop::V6(addr));
            }
        }
    }
    route
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RouteBuilder;
    use ironbgp_types::{AsPath, LocalPref, Nlri, Origin};

    fn nlri(s: &str) -> Nlri<Ipv4Addr> {
        s.parse().unwrap()
    }

    #[test]
    fn test_prepare_outbound_ebgp_transforms_route() {
        let local_as = 65000_u32;
        let local_next_hop = Ipv4Addr::new(10, 0, 0, 1);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .local_pref(LocalPref::new(100))
            .build();

        let out = prepare_outbound(
            route,
            PeerType::External,
            local_as,
            local_as,
            local_next_hop,
            false,
        );

        assert_eq!(out.as_path.path_length(), 1);
        assert_eq!(out.next_hop, Some(NextHop::V4(local_next_hop)));
        assert!(out.local_pref.is_none());
    }

    #[test]
    fn test_prepare_outbound_ibgp_leaves_route_unchanged() {
        let local_as = 65000_u32;
        let local_next_hop = Ipv4Addr::new(10, 0, 0, 1);
        let lp = LocalPref::new(100);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .local_pref(lp)
            .build();

        let out = prepare_outbound(
            route,
            PeerType::Internal,
            local_as,
            local_as,
            local_next_hop,
            false,
        );

        assert_eq!(out.as_path.path_length(), 0);
        assert!(out.next_hop.is_none());
        assert_eq!(out.local_pref, Some(lp));
    }

    fn nlri6(s: &str) -> Nlri<Ipv6Addr> {
        s.parse().unwrap()
    }

    #[test]
    fn test_prepare_outbound_v6_ebgp_transforms_route() {
        let local_as = 65000_u32;
        let local_v6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let route = RouteBuilder::new(nlri6("2001:db8::/32"), Origin::Igp, AsPath::new())
            .local_pref(LocalPref::new(100))
            .next_hop(NextHop::V6("2001:db8::9".parse().unwrap()))
            .build();

        let out = prepare_outbound_v6(
            route,
            PeerType::External,
            local_as,
            local_as,
            Some(local_v6),
            false,
        );

        assert_eq!(out.as_path.path_length(), 1);
        assert_eq!(out.next_hop, Some(NextHop::V6(local_v6)));
        assert!(out.local_pref.is_none());
    }

    #[test]
    fn test_prepare_outbound_v6_ibgp_leaves_route_unchanged() {
        let local_as = 65000_u32;
        let lp = LocalPref::new(100);
        let orig_nh: Ipv6Addr = "2001:db8::9".parse().unwrap();
        let route = RouteBuilder::new(nlri6("2001:db8::/32"), Origin::Igp, AsPath::new())
            .local_pref(lp)
            .next_hop(NextHop::V6(orig_nh))
            .build();

        let out = prepare_outbound_v6(route, PeerType::Internal, local_as, local_as, None, false);

        assert_eq!(out.as_path.path_length(), 0);
        assert_eq!(out.next_hop, Some(NextHop::V6(orig_nh)));
        assert_eq!(out.local_pref, Some(lp));
    }

    /// RFC 4271 §5.1.3: a locally originated route with no other next hop is
    /// announced with the speaker's "own IP address", to every kind of peer.
    #[test]
    fn test_prepare_outbound_v6_no_next_hop_takes_local_ipv6() {
        let local: Ipv6Addr = "2001:db8::ff".parse().unwrap();
        for peer_type in [
            PeerType::External,
            PeerType::Internal,
            PeerType::ConfedMember,
        ] {
            let route = RouteBuilder::new(nlri6("2001:db8::/32"), Origin::Igp, AsPath::new())
                .peer_type(PeerType::Local)
                .build();

            let out = prepare_outbound_v6(route, peer_type, 65000, 65000, Some(local), false);

            assert_eq!(out.next_hop, Some(NextHop::V6(local)), "{peer_type:?}");
        }
    }

    /// With no `local_ipv6` there is nothing to fill in, and no `::` is made up.
    #[test]
    fn test_prepare_outbound_v6_no_next_hop_and_no_local_ipv6_stays_empty() {
        for peer_type in [
            PeerType::External,
            PeerType::Internal,
            PeerType::ConfedMember,
        ] {
            let route = RouteBuilder::new(nlri6("2001:db8::/32"), Origin::Igp, AsPath::new())
                .peer_type(PeerType::Local)
                .build();

            let out = prepare_outbound_v6(route, peer_type, 65000, 65000, None, false);

            assert_eq!(out.next_hop, None, "{peer_type:?}");
        }
    }

    #[test]
    fn test_prepare_outbound_v6_ebgp_no_local_ipv6_does_not_rewrite() {
        let local_as = 65000_u32;
        let orig_nh: Ipv6Addr = "2001:db8::9".parse().unwrap();
        let route = RouteBuilder::new(nlri6("2001:db8::/32"), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V6(orig_nh))
            .build();

        let out = prepare_outbound_v6(route, PeerType::External, local_as, local_as, None, false);

        // AS_PATH is still prepended; NEXT_HOP is left as-is.
        assert_eq!(out.as_path.path_length(), 1);
        assert_eq!(out.next_hop, Some(NextHop::V6(orig_nh)));
    }

    #[test]
    fn test_prepare_outbound_next_hop_self_rewrites_ibgp_next_hop() {
        let local_as = 65000_u32;
        let local_next_hop = Ipv4Addr::new(10, 0, 0, 2);
        let orig_nh = Ipv4Addr::new(192, 0, 2, 1);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(orig_nh))
            .build();

        let out = prepare_outbound(
            route,
            PeerType::Internal,
            local_as,
            local_as,
            local_next_hop,
            true,
        );

        assert_eq!(out.next_hop, Some(NextHop::V4(local_next_hop)));
        assert_eq!(out.as_path.path_length(), 0, "iBGP must not prepend AS");
    }

    #[test]
    fn test_prepare_outbound_next_hop_self_false_leaves_ibgp_unchanged() {
        let local_as = 65000_u32;
        let local_next_hop = Ipv4Addr::new(10, 0, 0, 2);
        let orig_nh = Ipv4Addr::new(192, 0, 2, 1);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(orig_nh))
            .build();

        let out = prepare_outbound(
            route,
            PeerType::Internal,
            local_as,
            local_as,
            local_next_hop,
            false,
        );

        assert_eq!(out.next_hop, Some(NextHop::V4(orig_nh)));
    }

    #[test]
    fn test_prepare_outbound_v6_next_hop_self_rewrites_ibgp_next_hop() {
        let local_as = 65000_u32;
        let local_v6: Ipv6Addr = "2001:db8::2".parse().unwrap();
        let orig_nh: Ipv6Addr = "2001:db8::9".parse().unwrap();
        let route = RouteBuilder::new(nlri6("2001:db8::/32"), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V6(orig_nh))
            .build();

        let out = prepare_outbound_v6(
            route,
            PeerType::Internal,
            local_as,
            local_as,
            Some(local_v6),
            true,
        );

        assert_eq!(out.next_hop, Some(NextHop::V6(local_v6)));
        assert_eq!(out.as_path.path_length(), 0, "iBGP must not prepend AS");
    }

    #[test]
    fn test_prepare_outbound_v6_next_hop_self_no_local_ipv6_no_rewrite() {
        let local_as = 65000_u32;
        let orig_nh: Ipv6Addr = "2001:db8::9".parse().unwrap();
        let route = RouteBuilder::new(nlri6("2001:db8::/32"), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V6(orig_nh))
            .build();

        // next_hop_self=true but no local_ipv6 — cannot rewrite, route is unchanged
        let out = prepare_outbound_v6(route, PeerType::Internal, local_as, local_as, None, true);

        assert_eq!(out.next_hop, Some(NextHop::V6(orig_nh)));
    }

    // ── RFC 5065 §4.1(c): strip-then-prepend ordering for External peers ────

    #[test]
    fn test_external_strips_confed_before_prepending_public_as() {
        // A route that already carries a leading ConfedSequence (e.g.
        // relayed from a ConfedMember peer) must have that segment
        // stripped BEFORE `public_as` is prepended — otherwise the strip
        // (done later by AdjRibOut::insert) leaves two separate Sequence
        // segments instead of one canonically-merged one.
        use ironbgp_types::AsPathSegment;
        let local_as = 65001_u32;
        let public_as = 64500_u32; // confederation identifier
        let local_next_hop = Ipv4Addr::new(10, 0, 0, 1);
        let path = AsPath::from_segments(vec![
            AsPathSegment::ConfedSequence(vec![ironbgp_types::Asn::new(65100)]),
            AsPathSegment::Sequence(vec![ironbgp_types::Asn::new(100)]),
        ]);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, path).build();

        let out = prepare_outbound(
            route,
            PeerType::External,
            local_as,
            public_as,
            local_next_hop,
            false,
        );

        // Exactly one Sequence segment: [public_as, 100] — not two separate
        // segments from prepending onto an un-stripped confed-leading path.
        assert_eq!(out.as_path.segments().len(), 1);
        match &out.as_path.segments()[0] {
            AsPathSegment::Sequence(asns) => {
                assert_eq!(
                    asns,
                    &[
                        ironbgp_types::Asn::new(public_as),
                        ironbgp_types::Asn::new(100)
                    ]
                );
            }
            other => panic!("expected a single merged Sequence segment, got {other:?}"),
        }
    }

    #[test]
    fn test_external_prepends_public_as_not_local_as() {
        // When a confederation is configured, External peers must see
        // `public_as` (the confederation identifier) prepended — not
        // `local_as` (the private Member-AS Number).
        let local_as = 65001_u32; // private Member-AS Number
        let public_as = 64500_u32; // confederation identifier
        let local_next_hop = Ipv4Addr::new(10, 0, 0, 1);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new()).build();

        let out = prepare_outbound(
            route,
            PeerType::External,
            local_as,
            public_as,
            local_next_hop,
            false,
        );

        assert_eq!(
            out.as_path.segments()[0].asns(),
            &[ironbgp_types::Asn::new(public_as)]
        );
    }

    // ── RFC 5065 §4.1(b)/§5.1/§5.2: ConfedMember branch ──────────────────────

    #[test]
    fn test_confed_member_prepends_into_confed_sequence() {
        use ironbgp_types::AsPathSegment;
        let local_as = 65001_u32;
        let public_as = 64500_u32;
        let local_next_hop = Ipv4Addr::new(10, 0, 0, 1);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new()).build();

        let out = prepare_outbound(
            route,
            PeerType::ConfedMember,
            local_as,
            public_as,
            local_next_hop,
            false,
        );

        assert_eq!(out.as_path.segments().len(), 1);
        assert!(matches!(
            out.as_path.segments()[0],
            AsPathSegment::ConfedSequence(_)
        ));
        assert_eq!(
            out.as_path.segments()[0].asns(),
            &[ironbgp_types::Asn::new(local_as)]
        );
        // Confed segments don't count toward path length.
        assert_eq!(out.as_path.path_length(), 0);
    }

    #[test]
    fn test_confed_member_next_hop_unchanged_by_default() {
        // RFC 5065 §5.1: "by default it is unchanged" — unlike External,
        // ConfedMember must NOT get NEXT_HOP rewritten unless next_hop_self.
        let local_as = 65001_u32;
        let public_as = 64500_u32;
        let local_next_hop = Ipv4Addr::new(10, 0, 0, 1);
        let orig_nh = Ipv4Addr::new(192, 0, 2, 1);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(orig_nh))
            .build();

        let out = prepare_outbound(
            route,
            PeerType::ConfedMember,
            local_as,
            public_as,
            local_next_hop,
            false,
        );

        assert_eq!(out.next_hop, Some(NextHop::V4(orig_nh)));
    }

    #[test]
    fn test_confed_member_next_hop_self_rewrites() {
        let local_as = 65001_u32;
        let public_as = 64500_u32;
        let local_next_hop = Ipv4Addr::new(10, 0, 0, 1);
        let orig_nh = Ipv4Addr::new(192, 0, 2, 1);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(orig_nh))
            .build();

        let out = prepare_outbound(
            route,
            PeerType::ConfedMember,
            local_as,
            public_as,
            local_next_hop,
            true,
        );

        assert_eq!(out.next_hop, Some(NextHop::V4(local_next_hop)));
    }

    #[test]
    fn test_confed_member_local_pref_preserved() {
        // RFC 5065 §5.2: the eBGP-only LOCAL_PREF restriction is removed
        // for confederation-member peers.
        let local_as = 65001_u32;
        let public_as = 64500_u32;
        let local_next_hop = Ipv4Addr::new(10, 0, 0, 1);
        let lp = LocalPref::new(150);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .local_pref(lp)
            .build();

        let out = prepare_outbound(
            route,
            PeerType::ConfedMember,
            local_as,
            public_as,
            local_next_hop,
            false,
        );

        assert_eq!(out.local_pref, Some(lp));
    }

    #[test]
    fn test_confed_member_v6_prepends_into_confed_sequence() {
        use ironbgp_types::AsPathSegment;
        let local_as = 65001_u32;
        let public_as = 64500_u32;
        let local_v6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let route = RouteBuilder::new(nlri6("2001:db8::/32"), Origin::Igp, AsPath::new()).build();

        let out = prepare_outbound_v6(
            route,
            PeerType::ConfedMember,
            local_as,
            public_as,
            Some(local_v6),
            false,
        );

        assert!(matches!(
            out.as_path.segments()[0],
            AsPathSegment::ConfedSequence(_)
        ));
        assert_eq!(out.as_path.path_length(), 0);
    }

    /// Staleness is local RIB state (RFC 4724 §4.2 "mark them as stale
    /// routing information"), never a path attribute: the outbound copy of
    /// a `GrStale` route must equal the outbound copy of the same route
    /// fresh, for every peer type and both families, so `AdjRibOut`'s
    /// equality check sees no change (RFC 9494 §1: conventional GR resolves
    /// the trade-off "in favor of not advertising").
    #[test]
    fn test_prepare_outbound_never_carries_staleness() {
        use std::net::Ipv6Addr;
        let local_nh = Ipv4Addr::new(10, 0, 0, 1);
        let local_v6: Ipv6Addr = "2001:db8::ff".parse().unwrap();
        for peer_type in [
            PeerType::External,
            PeerType::ConfedMember,
            PeerType::Internal,
            PeerType::Local,
        ] {
            for next_hop_self in [false, true] {
                let fresh = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
                    .local_pref(LocalPref::new(300))
                    .build();
                let mut stale = fresh.clone();
                stale.staleness = Staleness::GrStale;
                let out_fresh =
                    prepare_outbound(fresh, peer_type, 65001, 65001, local_nh, next_hop_self);
                let out_stale =
                    prepare_outbound(stale, peer_type, 65001, 65001, local_nh, next_hop_self);
                assert_eq!(out_stale.staleness, Staleness::Fresh, "{peer_type:?}");
                assert_eq!(out_stale, out_fresh, "{peer_type:?}");

                let fresh6 = RouteBuilder::new(
                    "2001:db8:1::/48".parse::<Nlri<Ipv6Addr>>().unwrap(),
                    Origin::Igp,
                    AsPath::new(),
                )
                .build();
                let mut stale6 = fresh6.clone();
                stale6.staleness = Staleness::GrStale;
                let out_fresh6 = prepare_outbound_v6(
                    fresh6,
                    peer_type,
                    65001,
                    65001,
                    Some(local_v6),
                    next_hop_self,
                );
                let out_stale6 = prepare_outbound_v6(
                    stale6,
                    peer_type,
                    65001,
                    65001,
                    Some(local_v6),
                    next_hop_self,
                );
                assert_eq!(out_stale6.staleness, Staleness::Fresh, "{peer_type:?}");
                assert_eq!(out_stale6, out_fresh6, "{peer_type:?}");
            }
        }
    }

    // ── Originated routes under `OriginatedNextHop::Preserve` ────────────────
    //
    // RFC 4271 §5.1.3, external peer one hop away: "By default (if none of the
    // above conditions apply), the BGP speaker SHOULD use the IP address of the
    // interface that the speaker uses to establish the BGP connection to peer
    // X". That is a SHOULD, so keeping the given next hop is a configured
    // deviation, and these tests pin that it happens only when configured.

    use crate::next_hop::{NextHopTreatment, OriginatedNextHop};

    const GIVEN_V4: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 99);

    fn originated_v4() -> Route<Ipv4Addr> {
        RouteBuilder::new(nlri("203.0.113.0/24"), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(GIVEN_V4))
            .peer_type(PeerType::Local)
            .build()
    }

    fn originated_v6() -> Route<Ipv6Addr> {
        RouteBuilder::new(nlri6("2001:db8:1::/48"), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V6("2001:db8:ffff::99".parse().unwrap()))
            .peer_type(PeerType::Local)
            .build()
    }

    #[test]
    fn default_rewrites_an_originated_route_toward_ebgp() {
        let own = Ipv4Addr::new(198, 51, 100, 2);
        let out = prepare_outbound(
            originated_v4(),
            PeerType::External,
            65001,
            65001,
            own,
            NextHopTreatment::DEFAULT,
        );
        assert_eq!(out.next_hop, Some(NextHop::V4(own)));
    }

    #[test]
    fn preserve_keeps_an_originated_next_hop_for_every_peer_type() {
        let own = Ipv4Addr::new(198, 51, 100, 2);
        for peer_type in [
            PeerType::External,
            PeerType::Internal,
            PeerType::ConfedMember,
        ] {
            for next_hop_self in [false, true] {
                let out = prepare_outbound(
                    originated_v4(),
                    peer_type,
                    65001,
                    65001,
                    own,
                    NextHopTreatment::new(next_hop_self, OriginatedNextHop::Preserve),
                );
                assert_eq!(
                    out.next_hop,
                    Some(NextHop::V4(GIVEN_V4)),
                    "{peer_type:?} next_hop_self={next_hop_self}"
                );
            }
        }
    }

    /// The setting is about originated routes only: a route learned from
    /// another speaker is still rewritten toward an eBGP peer (§5.1.3's
    /// default), and `next_hop_self` still applies to it.
    #[test]
    fn preserve_does_not_touch_learned_routes() {
        let own = Ipv4Addr::new(198, 51, 100, 2);
        let preserve = NextHopTreatment::new(true, OriginatedNextHop::Preserve);
        for source in [PeerType::External, PeerType::Internal] {
            let learned = RouteBuilder::new(nlri("203.0.113.0/24"), Origin::Igp, AsPath::new())
                .next_hop(NextHop::V4(GIVEN_V4))
                .peer_type(source)
                .build();
            for peer_type in [PeerType::External, PeerType::Internal] {
                let out = prepare_outbound(learned.clone(), peer_type, 65001, 65001, own, preserve);
                assert_eq!(
                    out.next_hop,
                    Some(NextHop::V4(own)),
                    "{source:?}->{peer_type:?}"
                );
            }
        }
    }

    #[test]
    fn preserve_still_does_the_other_ebgp_transforms() {
        let out = prepare_outbound(
            RouteBuilder::new(nlri("203.0.113.0/24"), Origin::Igp, AsPath::new())
                .next_hop(NextHop::V4(GIVEN_V4))
                .local_pref(LocalPref::new(100))
                .peer_type(PeerType::Local)
                .build(),
            PeerType::External,
            65001,
            64500,
            Ipv4Addr::new(198, 51, 100, 2),
            NextHopTreatment::new(false, OriginatedNextHop::Preserve),
        );
        assert_eq!(out.as_path.path_length(), 1, "AS_PATH is still prepended");
        assert!(out.local_pref.is_none(), "LOCAL_PREF is still stripped");
    }

    #[test]
    fn v6_preserve_keeps_an_originated_next_hop_and_needs_no_local_address() {
        let given = originated_v6().next_hop;
        let own: Ipv6Addr = "2001:db8::2".parse().unwrap();
        for local in [Some(own), None] {
            for peer_type in [
                PeerType::External,
                PeerType::Internal,
                PeerType::ConfedMember,
            ] {
                let out = prepare_outbound_v6(
                    originated_v6(),
                    peer_type,
                    65001,
                    65001,
                    local,
                    NextHopTreatment::new(true, OriginatedNextHop::Preserve),
                );
                assert_eq!(out.next_hop, given, "{peer_type:?} local={local:?}");
            }
        }
    }

    #[test]
    fn v6_default_rewrites_an_originated_route_toward_ebgp() {
        let own: Ipv6Addr = "2001:db8::2".parse().unwrap();
        let out = prepare_outbound_v6(
            originated_v6(),
            PeerType::External,
            65001,
            65001,
            Some(own),
            NextHopTreatment::DEFAULT,
        );
        assert_eq!(out.next_hop, Some(NextHop::V6(own)));
    }

    /// An originated route "from this speaker" has no next hop of its own, so
    /// `preserve` has nothing to keep: it is sent the speaker's address
    /// (RFC 4271 §5.1.3, "SHOULD use its own IP address").
    #[test]
    fn v6_preserve_with_no_next_hop_still_uses_the_speakers_address() {
        let own: Ipv6Addr = "2001:db8::2".parse().unwrap();
        let bare = RouteBuilder::new(nlri6("2001:db8:1::/48"), Origin::Igp, AsPath::new())
            .peer_type(PeerType::Local)
            .build();
        let out = prepare_outbound_v6(
            bare,
            PeerType::External,
            65001,
            65001,
            Some(own),
            NextHopTreatment::new(false, OriginatedNextHop::Preserve),
        );
        assert_eq!(out.next_hop, Some(NextHop::V6(own)));
    }
}

#[cfg(test)]
#[path = "outbound_path_memo_tests.rs"]
mod path_memo_tests;
