//! How the tables hand out the routes they hold: [`RouteRef`] to read one,
//! [`SharedRoute`] to store one in a second table (ADR-113).
//!
//! Neither says how a table stores a route, and neither gives a way to change
//! a stored one. Code that changes a route takes a copy of its own
//! ([`RouteRef::to_route`]), edits that, and stores the result.

use std::fmt;
use std::net::Ipv4Addr;
use std::sync::Arc;

use ipnetx::interfaces::IpAddress;
use ironbgp_types::{AsPath, Asn, LocalPref, Med, NextHop, Nlri, Origin, PeerType};

use crate::route::{EffectiveRouterId, RareAttrs, Route, Staleness};

/// A read-only view of a route: what [`AdjRibIn`](crate::AdjRibIn) and
/// [`LocRib`](crate::LocRib) return for one they hold, and
/// [`Route::view`] for one that is not in a table.
///
/// `Copy`, and a few words at most: pass it by value. Making one, and reading
/// any attribute through it, allocates nothing and touches no reference
/// count. What it borrows lives as long as the table is borrowed, not as long
/// as the view, so an attribute can outlive the view it was read through.
///
/// Two views are equal when their routes are equal in every field, as two
/// [`Route`]s are.
///
/// There is no way to the stored route itself, only to its fields:
///
/// ```compile_fail,E0594
/// # use std::net::Ipv4Addr;
/// # use ironbgp_rib::RouteBuilder;
/// # use ironbgp_types::{AsPath, Nlri, Origin};
/// # let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
/// # let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::new()).build();
/// route.view().rare_or_default().otc = None;
/// ```
///
/// # Examples
///
/// ```
/// use std::net::Ipv4Addr;
/// use ironbgp_rib::RouteBuilder;
/// use ironbgp_types::{AsPath, LocalPref, Nlri, Origin};
///
/// let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
/// let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::new()).build();
/// let held = route.view();
///
/// // To change a route, take a copy; the one held is as it was.
/// let mut changed = held.to_route();
/// changed.local_pref = Some(LocalPref::new(200));
/// assert_eq!(held.local_pref(), None);
/// ```
#[derive(Clone, Copy, PartialEq)]
pub struct RouteRef<'a, A: IpAddress>(&'a Route<A>);

/// The route's own `Debug`.
impl<A: IpAddress> fmt::Debug for RouteRef<'_, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<'a, A: IpAddress> From<&'a Route<A>> for RouteRef<'a, A> {
    fn from(route: &'a Route<A>) -> Self {
        Self(route)
    }
}

impl<'a, A: IpAddress> RouteRef<'a, A> {
    /// A copy of the route to edit or keep: the fields, and a reference count
    /// on its `AS_PATH` and its rare attributes, which stay shared until the
    /// copy changes them.
    #[must_use]
    pub fn to_route(self) -> Route<A> {
        self.0.clone()
    }

    /// The prefix. By value: a table need not keep it beside the attributes.
    #[must_use]
    #[inline]
    pub fn nlri(self) -> Nlri<A> {
        self.0.nlri
    }

    /// Whether the two are read from one stored copy, not merely equal: for a
    /// test or a report that counts what tables share. `==` compares routes.
    #[must_use]
    pub fn ptr_eq(self, other: Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }

    /// See [`Route::origin`].
    #[must_use]
    #[inline]
    pub fn origin(self) -> Origin {
        self.0.origin
    }

    /// See [`Route::as_path`]. The `Arc`, for a caller that shares the path or
    /// compares which allocation it is.
    #[must_use]
    #[inline]
    pub fn as_path(self) -> &'a Arc<AsPath> {
        &self.0.as_path
    }

    /// See [`Route::next_hop`].
    #[must_use]
    #[inline]
    pub fn next_hop(self) -> Option<NextHop> {
        self.0.next_hop
    }

    /// See [`Route::local_pref`].
    #[must_use]
    #[inline]
    pub fn local_pref(self) -> Option<LocalPref> {
        self.0.local_pref
    }

    /// See [`Route::med`].
    #[must_use]
    #[inline]
    pub fn med(self) -> Option<Med> {
        self.0.med
    }

    /// See [`Route::peer_type`].
    #[must_use]
    #[inline]
    pub fn peer_type(self) -> PeerType {
        self.0.peer_type
    }

    /// See [`Route::received_at`].
    #[must_use]
    #[inline]
    pub fn received_at(self) -> u32 {
        self.0.received_at
    }

    /// See [`Route::peer_bgp_id`].
    #[must_use]
    #[inline]
    pub fn peer_bgp_id(self) -> Option<Ipv4Addr> {
        self.0.peer_bgp_id
    }

    /// See [`Route::staleness`].
    #[must_use]
    #[inline]
    pub fn staleness(self) -> Staleness {
        self.0.staleness
    }

    /// See [`Route::rare`]. The `Arc`, for a caller that checks which
    /// allocation it is; to read the attributes, use
    /// [`rare_or_default`](Self::rare_or_default).
    #[must_use]
    #[inline]
    pub fn rare(self) -> Option<&'a Arc<RareAttrs>> {
        self.0.rare.as_ref()
    }

    /// See [`Route::rare_or_default`].
    #[must_use]
    #[inline]
    pub fn rare_or_default(self) -> &'a RareAttrs {
        self.0.rare_or_default()
    }

    /// See [`Route::originator_id`].
    #[must_use]
    #[inline]
    pub fn originator_id(self) -> Option<Ipv4Addr> {
        self.0.originator_id()
    }

    /// The `ONLY_TO_CUSTOMER` attribute (RFC 9234 §3): see
    /// [`RareAttrs::otc`].
    #[must_use]
    #[inline]
    pub fn otc(self) -> Option<Asn> {
        self.0.rare.as_deref().and_then(|r| r.otc)
    }

    /// See [`Route::next_hop_required`].
    #[must_use]
    #[inline]
    pub fn next_hop_required(self) -> bool {
        self.0.next_hop_required()
    }

    /// See [`Route::cluster_list_len`].
    #[must_use]
    #[inline]
    pub fn cluster_list_len(self) -> usize {
        self.0.cluster_list_len()
    }

    /// See [`Route::effective_router_id`].
    #[must_use]
    #[inline]
    pub fn effective_router_id(self) -> EffectiveRouterId {
        self.0.effective_router_id()
    }
}

/// A route as the tables store it: an owned handle, cheap to clone, that a
/// caller gives to a second table so that the route is stored once.
///
/// [`AdjRibIn::insert`](crate::AdjRibIn::insert) and
/// [`LocRib::insert`](crate::LocRib::insert) take one, or a [`Route`], which
/// becomes one. The route in it cannot be changed; [`view`](Self::view) reads
/// it.
///
/// Two are equal when their routes are equal in every field, shared or not.
///
/// # Examples
///
/// ```
/// use std::net::Ipv4Addr;
/// use ironbgp_rib::{RouteBuilder, SharedRoute};
/// use ironbgp_types::{AsPath, Nlri, Origin};
///
/// let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
/// let route = SharedRoute::from(RouteBuilder::new(nlri, Origin::Igp, AsPath::new()).build());
/// let other = route.clone();
/// assert!(other.view().ptr_eq(route.view()));
/// ```
#[derive(Clone, PartialEq)]
pub struct SharedRoute<A: IpAddress>(Arc<Route<A>>);

impl<A: IpAddress> From<Route<A>> for SharedRoute<A> {
    fn from(route: Route<A>) -> Self {
        Self(Arc::new(route))
    }
}

/// The route's own `Debug`.
impl<A: IpAddress> fmt::Debug for SharedRoute<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<A: IpAddress> SharedRoute<A> {
    /// Reads the route.
    #[must_use]
    #[inline]
    pub fn view(&self) -> RouteRef<'_, A> {
        RouteRef(&self.0)
    }

    /// The same route under `nlri`, another spelling of its prefix: how a
    /// table makes a route it is given canonical. Copies the route first if it
    /// is shared, and does nothing if it has that spelling already.
    pub(crate) fn respelled(mut self, nlri: Nlri<A>) -> Self {
        if self.0.nlri != nlri {
            Arc::make_mut(&mut self.0).nlri = nlri;
        }
        self
    }

    /// Marks this holder's route stale (RFC 4724 §4.2). Copies the route first
    /// if it is shared, so no other holder's is marked.
    pub(crate) fn mark_stale(&mut self) {
        Arc::make_mut(&mut self.0).staleness = Staleness::GrStale;
    }
}

#[cfg(test)]
mod tests {
    use ironbgp_types::Community;

    use super::*;
    use crate::RouteBuilder;

    fn route() -> Route<Ipv4Addr> {
        let mut route = RouteBuilder::new(
            "192.0.2.0/24".parse().unwrap(),
            Origin::Egp,
            AsPath::from_sequence(vec![Asn::new(64497)]),
        )
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .local_pref(LocalPref::new(150))
        .med(Med::new(7))
        .peer_type(PeerType::Internal)
        .peer_bgp_id(Ipv4Addr::new(10, 0, 0, 1))
        .originator_id(Ipv4Addr::new(10, 0, 0, 2))
        .cluster_list(vec![1, 2])
        .community(Community::from_parts(64496, 1))
        .otc(Asn::new(64511))
        .next_hop_required()
        .build();
        route.received_at = 1_000;
        route.staleness = Staleness::GrStale;
        route
    }

    /// Each accessor answers with its own field. Destructured, so that a new
    /// field of `Route` does not compile here until it is given one.
    #[test]
    fn a_view_reads_every_field() {
        let route = route();
        let view = route.view();
        let Route {
            nlri,
            origin,
            as_path,
            next_hop,
            local_pref,
            med,
            peer_type,
            received_at,
            peer_bgp_id,
            rare,
            staleness,
        } = &route;
        assert_eq!(view.nlri(), *nlri);
        assert_eq!(view.origin(), *origin);
        assert!(Arc::ptr_eq(view.as_path(), as_path));
        assert_eq!(view.next_hop(), *next_hop);
        assert_eq!(view.local_pref(), *local_pref);
        assert_eq!(view.med(), *med);
        assert_eq!(view.peer_type(), *peer_type);
        assert_eq!(view.received_at(), *received_at);
        assert_eq!(view.peer_bgp_id(), *peer_bgp_id);
        assert!(Arc::ptr_eq(view.rare().unwrap(), rare.as_ref().unwrap()));
        assert_eq!(view.staleness(), *staleness);
        assert_eq!(view.rare_or_default().communities.len(), 1);
        assert_eq!(view.originator_id(), Some(Ipv4Addr::new(10, 0, 0, 2)));
        assert_eq!(view.effective_router_id().get(), view.originator_id());
        assert_eq!(view.cluster_list_len(), 2);
        assert_eq!(view.otc(), Some(Asn::new(64511)));
        assert!(view.next_hop_required());
        assert_eq!(view.to_route(), route);
    }

    /// A read touches no reference count (ADR-113: no change of cost on the
    /// receive path or in selection), and a view is passed in registers.
    #[test]
    fn a_read_takes_no_reference() {
        let route = route();
        let shared = SharedRoute::from(route.clone());
        let counts = || {
            (
                Arc::strong_count(&shared.0),
                Arc::strong_count(&route.as_path),
                Arc::strong_count(route.rare.as_ref().unwrap()),
            )
        };
        let before = counts();
        let view = shared.view();
        let copy = view;
        let (path, rare) = (copy.as_path(), copy.rare());
        assert_eq!(counts(), before);
        assert!(!path.is_empty() && rare.is_some());
        assert!(std::mem::size_of::<RouteRef<'_, Ipv4Addr>>() <= 16);
    }

    /// Marking or respelling one holder's route leaves the others' as it was.
    #[test]
    fn a_change_to_one_holder_does_not_reach_another() {
        let mut fresh = route();
        fresh.staleness = Staleness::Fresh;
        let kept = SharedRoute::from(fresh);
        let mut marked = kept.clone();
        assert!(marked.view().ptr_eq(kept.view()));
        marked.mark_stale();
        assert_eq!(marked.view().staleness(), Staleness::GrStale);
        assert_eq!(kept.view().staleness(), Staleness::Fresh);

        let nlri = "198.51.100.0/24".parse().unwrap();
        let respelled = kept.clone().respelled(nlri);
        assert_eq!(respelled.view().nlri(), nlri);
        assert_ne!(kept.view().nlri(), nlri);
        // The spelling it has: nothing to copy.
        let same = kept.clone().respelled(kept.view().nlri());
        assert!(same.view().ptr_eq(kept.view()));
    }
}
