//! How the tables hand out the routes they hold: [`RouteRef`] to read one,
//! [`SharedRoute`] to store one in a second table (ADR-113).
//!
//! Neither gives a way to change a stored route's attributes, which other
//! routes may share ([`records`](crate::AttrRecord)). Code that changes a route takes a copy of its own
//! ([`RouteRef::to_route`]), edits that, and stores the result.

use std::fmt;
use std::net::Ipv4Addr;
use std::sync::Arc;

use ipnetx::interfaces::IpAddress;
use ironbgp_types::{AsPath, Asn, LocalPref, Med, NextHop, Nlri, Origin, PeerType};

use crate::{
    canonical::CanonicalNlri,
    prefix_table::Prefixed,
    records::AttrRecord,
    route::{EffectiveRouterId, RareAttrs, Route, RouteAttrs, Staleness},
};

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
#[derive(Clone, Copy)]
pub struct RouteRef<'a, A: IpAddress> {
    nlri: Nlri<A>,
    staleness: Staleness,
    attrs: &'a RouteAttrs,
}

/// The route's own `Debug`.
impl<A: IpAddress> fmt::Debug for RouteRef<'_, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Route")
            .field("nlri", &self.nlri)
            .field("staleness", &self.staleness)
            .field("attrs", self.attrs)
            .finish()
    }
}

impl<A: IpAddress> PartialEq for RouteRef<'_, A> {
    fn eq(&self, other: &Self) -> bool {
        self.nlri == other.nlri
            && self.staleness == other.staleness
            && (self.ptr_eq(*other) || self.attrs == other.attrs)
    }
}

impl<'a, A: IpAddress> From<&'a Route<A>> for RouteRef<'a, A> {
    fn from(route: &'a Route<A>) -> Self {
        Self::new(route.nlri, route.staleness, &route.attrs)
    }
}

impl<'a, A: IpAddress> RouteRef<'a, A> {
    /// A view put together by a table from where it keeps each part.
    #[inline]
    pub(crate) fn new(nlri: Nlri<A>, staleness: Staleness, attrs: &'a RouteAttrs) -> Self {
        Self {
            nlri,
            staleness,
            attrs,
        }
    }

    /// A copy of the route to edit or keep: the fields, and a reference count
    /// on its `AS_PATH` and its rare attributes, which stay shared until the
    /// copy changes them.
    #[must_use]
    pub fn to_route(self) -> Route<A> {
        Route {
            nlri: self.nlri,
            staleness: self.staleness,
            attrs: self.attrs.clone(),
        }
    }

    /// The prefix. By value: a table need not keep it beside the attributes.
    #[must_use]
    #[inline]
    pub fn nlri(self) -> Nlri<A> {
        self.nlri
    }

    /// Whether the attributes of the two are read from one stored record, not
    /// merely equal: for a test or a report that counts what tables share.
    /// Their prefixes may differ, and one may be stale. `==` compares routes.
    #[must_use]
    pub fn ptr_eq(self, other: Self) -> bool {
        std::ptr::eq(self.attrs, other.attrs)
    }

    /// The attributes, where the record has them.
    pub(crate) fn attrs(self) -> &'a RouteAttrs {
        self.attrs
    }

    /// See [`RouteAttrs::origin`].
    #[must_use]
    #[inline]
    pub fn origin(self) -> Origin {
        self.attrs.origin
    }

    /// See [`RouteAttrs::as_path`]. The `Arc`, for a caller that shares the path or
    /// compares which allocation it is.
    #[must_use]
    #[inline]
    pub fn as_path(self) -> &'a Arc<AsPath> {
        &self.attrs.as_path
    }

    /// See [`RouteAttrs::next_hop`].
    #[must_use]
    #[inline]
    pub fn next_hop(self) -> Option<NextHop> {
        self.attrs.next_hop
    }

    /// See [`RouteAttrs::local_pref`].
    #[must_use]
    #[inline]
    pub fn local_pref(self) -> Option<LocalPref> {
        self.attrs.local_pref
    }

    /// See [`RouteAttrs::med`].
    #[must_use]
    #[inline]
    pub fn med(self) -> Option<Med> {
        self.attrs.med
    }

    /// See [`RouteAttrs::peer_type`].
    #[must_use]
    #[inline]
    pub fn peer_type(self) -> PeerType {
        self.attrs.peer_type
    }

    /// See [`RouteAttrs::peer_bgp_id`].
    #[must_use]
    #[inline]
    pub fn peer_bgp_id(self) -> Option<Ipv4Addr> {
        self.attrs.peer_bgp_id
    }

    /// See [`Route::staleness`].
    #[must_use]
    #[inline]
    pub fn staleness(self) -> Staleness {
        self.staleness
    }

    /// See [`RouteAttrs::rare`]. The `Arc`, for a caller that checks which
    /// allocation it is; to read the attributes, use
    /// [`rare_or_default`](Self::rare_or_default).
    #[must_use]
    #[inline]
    pub fn rare(self) -> Option<&'a Arc<RareAttrs>> {
        self.attrs.rare.as_ref()
    }

    /// See [`RouteAttrs::rare_or_default`].
    #[must_use]
    #[inline]
    pub fn rare_or_default(self) -> &'a RareAttrs {
        self.attrs.rare_or_default()
    }

    /// See [`RouteAttrs::originator_id`].
    #[must_use]
    #[inline]
    pub fn originator_id(self) -> Option<Ipv4Addr> {
        self.attrs.originator_id()
    }

    /// The `ONLY_TO_CUSTOMER` attribute (RFC 9234 §3): see
    /// [`RareAttrs::otc`].
    #[must_use]
    #[inline]
    pub fn otc(self) -> Option<Asn> {
        self.attrs.rare.as_deref().and_then(|r| r.otc)
    }

    /// See [`RouteAttrs::next_hop_required`].
    #[must_use]
    #[inline]
    pub fn next_hop_required(self) -> bool {
        self.attrs.next_hop_required()
    }

    /// See [`RouteAttrs::cluster_list_len`].
    #[must_use]
    #[inline]
    pub fn cluster_list_len(self) -> usize {
        self.attrs.cluster_list_len()
    }

    /// See [`RouteAttrs::effective_router_id`].
    #[must_use]
    #[inline]
    pub fn effective_router_id(self) -> EffectiveRouterId {
        self.attrs.effective_router_id()
    }
}

/// A route as the tables store it: its prefix, whether it is stale, and the
/// [`AttrRecord`] it shares with the routes that have the same attributes.
///
/// [`AdjRibIn::insert`](crate::AdjRibIn::insert) and
/// [`LocRib::insert`](crate::LocRib::insert) take one, or a [`Route`], which
/// becomes one with a record of its own. Cheap to clone, so a caller gives a
/// second table a clone and the attributes are stored once. They cannot be
/// changed; [`view`](Self::view) reads the route.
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
#[derive(Clone)]
pub struct SharedRoute<A: IpAddress> {
    pub(crate) nlri: Nlri<A>,
    pub(crate) staleness: Staleness,
    pub(crate) record: AttrRecord,
}

// ADR-113: a stored route is no larger than the pointer to a `Route` and its
// prefix were. The sizes are those of 64-bit pointers.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<SharedRoute<Ipv4Addr>>() == 16);
    assert!(std::mem::size_of::<SharedRoute<std::net::Ipv6Addr>>() == 32);
    assert!(std::mem::size_of::<RouteRef<'_, Ipv4Addr>>() == 16);
};

impl<A: IpAddress> From<Route<A>> for SharedRoute<A> {
    fn from(route: Route<A>) -> Self {
        // Destructured so that a new field of `Route` must be placed here.
        let Route {
            nlri,
            staleness,
            attrs,
        } = route;
        Self {
            nlri,
            staleness,
            record: AttrRecord::new(attrs),
        }
    }
}

impl<A: IpAddress> PartialEq for SharedRoute<A> {
    fn eq(&self, other: &Self) -> bool {
        self.view() == other.view()
    }
}

/// The route's own `Debug`.
impl<A: IpAddress> fmt::Debug for SharedRoute<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.view().fmt(f)
    }
}

impl<A: IpAddress> Prefixed for SharedRoute<A> {
    type Addr = A;

    fn prefix(&self) -> Nlri<A> {
        self.nlri
    }
}

impl<A: IpAddress> SharedRoute<A> {
    /// A route for `nlri`, not stale, with the attributes of `record`.
    #[must_use]
    pub fn new(nlri: Nlri<A>, record: AttrRecord) -> Self {
        Self {
            nlri,
            staleness: Staleness::Fresh,
            record,
        }
    }

    /// Reads the route.
    #[must_use]
    #[inline]
    pub fn view(&self) -> RouteRef<'_, A> {
        RouteRef::new(self.nlri, self.staleness(), self.record.attrs())
    }

    /// The route `edited`, a changed copy of this one ([`RouteRef::to_route`]),
    /// as the tables store it: this route again if nothing in it changed, and
    /// otherwise with a record from `records`.
    #[must_use]
    pub fn edited(&self, edited: Route<A>, records: &mut crate::RecordSet) -> Self {
        if edited.view() == self.view() {
            return self.clone();
        }
        let Route {
            nlri,
            staleness,
            attrs,
        } = edited;
        Self {
            nlri,
            staleness,
            record: records.share(attrs),
        }
    }

    fn staleness(&self) -> Staleness {
        #[cfg(test)]
        if self.record.defects().is_stale() {
            return Staleness::GrStale;
        }
        self.staleness
    }

    /// The same route under the canonical spelling of its prefix, as every
    /// table stores it.
    pub(crate) fn canonical(mut self) -> (CanonicalNlri<A>, Self) {
        let key = CanonicalNlri::new(self.nlri);
        self.nlri = key.nlri();
        (key, self)
    }

    /// Marks this route stale (RFC 4724 §4.2), and no other: staleness is not
    /// in the record.
    pub(crate) fn mark_stale(&mut self) {
        #[cfg(test)]
        if crate::mutants::active(crate::mutants::Mutant::StalenessInRecord) {
            self.record.defects().mark_stale();
            return;
        }
        self.staleness = Staleness::GrStale;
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
        route.staleness = Staleness::GrStale;
        route
    }

    /// Each accessor answers with its own field. Destructured, so that a new
    /// field does not compile here until it is given one.
    #[test]
    fn a_view_reads_every_field() {
        let route = route();
        let view = route.view();
        let Route {
            nlri,
            staleness,
            attrs,
        } = &route;
        let RouteAttrs {
            origin,
            as_path,
            next_hop,
            local_pref,
            med,
            peer_type,
            peer_bgp_id,
            rare,
        } = attrs;
        assert_eq!(view.nlri(), *nlri);
        assert_eq!(view.origin(), *origin);
        assert!(Arc::ptr_eq(view.as_path(), as_path));
        assert_eq!(view.next_hop(), *next_hop);
        assert_eq!(view.local_pref(), *local_pref);
        assert_eq!(view.med(), *med);
        assert_eq!(view.peer_type(), *peer_type);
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

    /// Marking or respelling one holder's route leaves the others' as it was,
    /// and copies no attributes.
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
        assert!(marked.view().ptr_eq(kept.view()));
        assert_ne!(marked, kept);

        let host: Nlri<Ipv4Addr> = "192.0.2.77/24".parse().unwrap();
        let other = SharedRoute::new(host, kept.record.clone());
        let (key, canonical) = other.clone().canonical();
        assert_eq!(canonical.view().nlri(), "192.0.2.0/24".parse().unwrap());
        assert_eq!(canonical.view().nlri(), key.nlri());
        assert_eq!(other.view().nlri(), host);
        assert!(canonical.view().ptr_eq(kept.view()));
    }

    /// A copy left as it was is the same stored route; a changed one gets a
    /// record, shared with an equal change; the original keeps its own.
    #[test]
    fn an_edited_copy_shares_only_with_its_equals() {
        let kept = SharedRoute::from(route());
        let mut records = crate::RecordSet::new();
        let same = kept.edited(kept.view().to_route(), &mut records);
        assert!(same.view().ptr_eq(kept.view()));

        let mut change = |med| {
            let mut copy = kept.view().to_route();
            copy.med = Some(Med::new(med));
            kept.edited(copy, &mut records)
        };
        let (one, other, again) = (change(1), change(2), change(1));
        assert_eq!(one.view().med(), Some(Med::new(1)));
        assert_eq!(other.view().med(), Some(Med::new(2)));
        assert!(again.view().ptr_eq(one.view()));
        assert!(!other.view().ptr_eq(one.view()));
        assert_eq!(one.view().staleness(), Staleness::GrStale);
        assert_eq!(kept.view(), route().view());
    }
}
