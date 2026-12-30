use ipnetx::interfaces::IpAddress;
use ironbgp_types::Nlri;

use crate::{
    canonical::CanonicalNlri,
    peer::PeerId,
    prefix_table::PrefixTable,
    route_ref::{RouteRef, SharedRoute},
};

/// Per-peer inbound routing table — routes exactly as received, before policy.
///
/// `AdjRibIn` stores one route per prefix per peer. When a BGP UPDATE arrives,
/// the session layer writes the advertised routes here and removes withdrawn
/// ones. Import policy is applied *outside* this table — after the caller
/// reads routes from here, it applies policy and inserts the accepted routes
/// into [`LocRib`](crate::LocRib).
///
/// Storing the pre-policy routes separately from the post-policy [`LocRib`](crate::LocRib)
/// is what makes soft reconfiguration possible: if you change your import
/// policy, you re-process the `AdjRibIn` without asking the peer to
/// re-advertise.
///
/// # Prefix identity
///
/// Bits beyond the prefix length are irrelevant (RFC 4271 §4.3, RFC 4760 §5):
/// every method accepts any spelling of an NLRI, and stored routes and keys are
/// canonical, with those bits zero.
///
/// # Examples
///
/// ```
/// use std::net::{IpAddr, Ipv4Addr};
/// use ironbgp_rib::{AdjRibIn, PeerId, RouteBuilder};
/// use ironbgp_types::{AsPath, Nlri, Origin};
///
/// let peer = PeerId::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));
/// let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer);
///
/// let nlri: Nlri<Ipv4Addr> = "192.168.1.0/24".parse().unwrap();
/// let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::new()).build();
///
/// rib.insert(route);
/// assert_eq!(rib.len(), 1);
///
/// rib.withdraw(&nlri);
/// assert!(rib.is_empty());
/// ```
#[derive(Clone)]
pub struct AdjRibIn<A: IpAddress> {
    peer: PeerId,
    /// Each entry is the prefix, whether the route is stale, and the record
    /// of its attributes, which the routes of one UPDATE share, with each
    /// other and with the Loc-RIB when import policy leaves them as they were
    /// (most routes): 16 bytes an IPv4 route (ADR-113).
    routes: PrefixTable<SharedRoute<A>>,
}

impl<A: IpAddress> AdjRibIn<A> {
    /// Creates an empty `AdjRibIn` for the given peer.
    #[must_use]
    pub fn new(peer: PeerId) -> Self {
        Self {
            peer,
            routes: PrefixTable::default(),
        }
    }

    /// Returns the peer this table belongs to.
    #[must_use]
    pub fn peer(&self) -> PeerId {
        self.peer
    }

    /// Inserts or replaces a route.
    ///
    /// If the peer previously advertised a different route for this prefix,
    /// the old route is replaced and returned. The route is stored with its
    /// NLRI in canonical form (see [prefix identity](AdjRibIn#prefix-identity)).
    ///
    /// # Examples
    ///
    /// ```
    /// use std::net::{IpAddr, Ipv4Addr};
    /// use ironbgp_rib::{AdjRibIn, PeerId, RouteBuilder};
    /// use ironbgp_types::{AsPath, Nlri, Origin};
    ///
    /// let peer = PeerId::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));
    /// let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer);
    ///
    /// let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
    /// let old = rib.insert(RouteBuilder::new(nlri, Origin::Igp, AsPath::new()).build());
    /// assert!(old.is_none());
    /// ```
    ///
    /// Takes a [`Route`](crate::Route) or a [`SharedRoute`]: a caller that
    /// also gives the same route to the [`LocRib`](crate::LocRib) passes a
    /// clone of one `SharedRoute` to each, and its attributes are stored once.
    /// Nothing done to one table's route changes the other's.
    pub fn insert(&mut self, route: impl Into<SharedRoute<A>>) -> Option<SharedRoute<A>> {
        let (_, route) = route.into().canonical();
        #[cfg(test)]
        if crate::mutants::active(crate::mutants::Mutant::RecordEditedInPlace)
            && let Some(held) = self.routes.get(CanonicalNlri::new(route.nlri))
            && held.record.defects().edit(route.record.attrs().clone())
        {
            return Some(held.clone());
        }
        self.routes.insert(route)
    }

    /// Removes the route for a prefix and returns it, if present.
    ///
    /// Called when the peer sends a WITHDRAW for this prefix.
    pub fn withdraw(&mut self, nlri: &Nlri<A>) -> Option<SharedRoute<A>> {
        self.routes.remove(CanonicalNlri::new(*nlri))
    }

    /// Returns the route for a prefix, if present.
    #[must_use]
    pub fn get(&self, nlri: &Nlri<A>) -> Option<RouteRef<'_, A>> {
        self.routes
            .get(CanonicalNlri::new(*nlri))
            .map(SharedRoute::view)
    }

    /// The stored route for a prefix as the shared handle, for a caller that
    /// passes it on to the [`LocRib`](crate::LocRib) unchanged.
    #[must_use]
    pub fn get_shared(&self, nlri: &Nlri<A>) -> Option<&SharedRoute<A>> {
        self.routes.get(CanonicalNlri::new(*nlri))
    }

    /// Iterates over all `(prefix, route)` pairs in this table.
    pub fn routes(&self) -> impl Iterator<Item = (&Nlri<A>, RouteRef<'_, A>)> {
        self.shared_routes()
            .map(|(nlri, route)| (nlri, route.view()))
    }

    /// [`routes`](Self::routes) as the shared handles, for a caller that
    /// passes routes on to the [`LocRib`](crate::LocRib) unchanged.
    pub fn shared_routes(&self) -> impl Iterator<Item = (&Nlri<A>, &SharedRoute<A>)> {
        self.routes.table.iter().map(|route| (&route.nlri, route))
    }

    /// The routes of the `n`th part of this table, or `None` past the last: a
    /// walk of the table in steps, from part 0, with changes in between.
    ///
    /// A part is at most [`SEGMENT_ENTRIES`](crate::growing::SEGMENT_ENTRIES)
    /// routes. The walk visits every prefix that has a route throughout, some
    /// perhaps twice; one inserted meanwhile it may miss. A table that was
    /// [cleared](Self::clear) meanwhile holds only such routes.
    #[must_use]
    pub fn part(
        &self,
        n: usize,
    ) -> Option<impl ExactSizeIterator<Item = (&Nlri<A>, RouteRef<'_, A>)>> {
        self.routes
            .table
            .segment(n)
            .map(|part| part.map(|route| (&route.nlri, route.view())))
    }

    /// Returns the number of prefixes in this table.
    #[must_use]
    pub fn len(&self) -> usize {
        self.routes.table.len()
    }

    /// Returns `true` if this table contains no routes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.routes.table.is_empty()
    }

    /// Marks all held routes [`Staleness::GrStale`](crate::Staleness::GrStale)
    /// (RFC 4724 §4.2) in place and returns how many were marked.
    ///
    /// Called when a Graceful-Restart-capable peer's session ends while GR
    /// is in effect: the Receiving Speaker "MUST retain the routes received
    /// from the peer [...] and MUST mark them as stale routing information".
    ///
    /// Nothing is returned for re-insertion into the Loc-RIB on purpose. This
    /// table holds routes *before* import policy, including ones policy
    /// rejected, so handing them out as ready-made candidates is how a
    /// rejected route (or one whose `LOCAL_PREF`/OTC policy had rewritten) used
    /// to bypass eligibility during GR. The caller re-classifies the marked
    /// routes through its import pipeline instead, which yields the post-policy
    /// candidates carrying the new staleness.
    ///
    /// Staleness does **not** change a route's preference — a conventional-GR
    /// stale route competes on its attributes as before (RFC 9494 §1: "in
    /// conventional GR, route preference is not affected"). Stale routes leave
    /// by replacement (an ordinary [`insert`](Self::insert) of the re-announced
    /// route), by the End-of-RIB sweep, or by Restart Time expiry — all driven
    /// by the caller.
    pub fn mark_all_stale(&mut self) -> usize {
        // Written in this table's entries: a candidate the Loc-RIB made from
        // one is replaced by re-classification, not by this mark.
        for route in self.routes.table.iter_mut() {
            route.mark_stale();
        }
        self.routes.table.len()
    }

    /// Removes all routes from this table, and returns them for the caller to
    /// free: a full table takes tens of milliseconds to free, which the
    /// daemon does off its state lock (ADR-071).
    ///
    /// Called when the peer session terminates. The `AdjRibIn` is kept in
    /// place so it can be repopulated when the session re-establishes.
    #[must_use = "the routes removed, to free where it costs nothing"]
    pub fn clear(&mut self) -> impl Sized + use<A> {
        std::mem::take(&mut self.routes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Route, Staleness};
    use ironbgp_types::{AsPath, Asn, LocalPref, Origin};
    use std::net::{IpAddr, Ipv4Addr};

    fn peer() -> PeerId {
        PeerId::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)))
    }

    fn nlri(s: &str) -> Nlri<Ipv4Addr> {
        s.parse().unwrap()
    }

    fn route(prefix: &str) -> Route<Ipv4Addr> {
        crate::RouteBuilder::new(nlri(prefix), Origin::Igp, AsPath::new()).build()
    }

    #[test]
    fn test_adj_rib_in_new() {
        let rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        assert!(rib.is_empty());
        assert_eq!(rib.len(), 0);
        assert_eq!(rib.peer(), peer());
    }

    #[test]
    fn test_adj_rib_in_insert_and_get() {
        let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        let n = nlri("10.0.0.0/8");
        rib.insert(route("10.0.0.0/8"));
        assert_eq!(rib.len(), 1);
        assert!(rib.get(&n).is_some());
    }

    #[test]
    fn test_adj_rib_in_insert_returns_old() {
        use crate::RouteBuilder;
        let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        let n = nlri("10.0.0.0/8");

        let old = rib.insert(RouteBuilder::new(n, Origin::Igp, AsPath::new()).build());
        assert!(old.is_none());

        let old = rib.insert(
            RouteBuilder::new(n, Origin::Igp, AsPath::new())
                .local_pref(LocalPref::new(200))
                .build(),
        );
        assert!(old.is_some());
        assert_eq!(old.unwrap().view().local_pref(), None); // replaced the one without LP
    }

    #[test]
    fn test_adj_rib_in_withdraw() {
        let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        let n = nlri("10.0.0.0/8");
        rib.insert(route("10.0.0.0/8"));

        let withdrawn = rib.withdraw(&n);
        assert!(withdrawn.is_some());
        assert!(rib.is_empty());
    }

    #[test]
    fn test_adj_rib_in_withdraw_absent() {
        let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        let n = nlri("10.0.0.0/8");
        assert!(rib.withdraw(&n).is_none());
    }

    #[test]
    fn test_adj_rib_in_multiple_prefixes() {
        let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        rib.insert(route("10.0.0.0/8"));
        rib.insert(route("192.168.0.0/16"));
        rib.insert(route("172.16.0.0/12"));
        assert_eq!(rib.len(), 3);
    }

    #[test]
    fn test_adj_rib_in_routes_iterator() {
        let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        rib.insert(route("10.0.0.0/8"));
        rib.insert(route("192.168.0.0/16"));
        assert_eq!(rib.routes().count(), 2);
    }

    #[test]
    fn the_parts_are_the_table() {
        let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        for i in 0..5_000_u32 {
            let n = Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap();
            rib.insert(crate::RouteBuilder::new(n, Origin::Igp, AsPath::new()).build());
        }
        let mut walked = Vec::new();
        let mut n = 0;
        while let Some(part) = rib.part(n) {
            assert!(part.len() <= crate::growing::SEGMENT_ENTRIES);
            walked.extend(part.map(|(nlri, route)| {
                assert_eq!(*nlri, route.nlri());
                *nlri
            }));
            n += 1;
        }
        assert!(n > 1, "one part");
        walked.sort_unstable();
        let mut all: Vec<_> = rib.routes().map(|(nlri, _)| *nlri).collect();
        all.sort_unstable();
        assert_eq!(walked, all);
        drop(rib.clear());
        assert!(rib.part(1).is_none());
    }

    #[test]
    fn test_adj_rib_in_clear() {
        let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        rib.insert(route("10.0.0.0/8"));
        rib.insert(route("192.168.0.0/16"));
        assert_eq!(rib.len(), 2);
        drop(rib.clear());
        assert!(rib.is_empty());
        assert_eq!(rib.peer(), peer()); // peer identity preserved
    }

    #[test]
    fn test_adj_rib_in_same_prefix_different_asn_in_path() {
        use crate::RouteBuilder;
        let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        let n = nlri("10.0.0.0/8");

        rib.insert(
            RouteBuilder::new(n, Origin::Igp, AsPath::from_sequence(vec![Asn::new(65001)])).build(),
        );
        rib.insert(
            RouteBuilder::new(n, Origin::Igp, AsPath::from_sequence(vec![Asn::new(65002)])).build(),
        );

        // Still only one route — same prefix, second overwrites first
        assert_eq!(rib.len(), 1);
        assert_eq!(
            rib.get(&n).unwrap().as_path().origin_as(Asn::new(65000)),
            Some(Asn::new(65002))
        );
    }

    /// RFC 4724 §4.2: the Receiving Speaker "MUST retain the routes [...] and
    /// MUST mark them as stale" — every held route becomes `GrStale` with
    /// its attributes untouched, and the count reports how many were marked.
    #[test]
    fn test_mark_all_stale_marks_every_route_and_keeps_attributes() {
        let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        let preferred = crate::RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .local_pref(LocalPref::new(300))
            .build();
        rib.insert(preferred.clone());
        rib.insert(route("172.16.0.0/12"));

        assert_eq!(rib.mark_all_stale(), 2);
        assert!(
            rib.routes()
                .all(|(_, r)| r.staleness() == Staleness::GrStale)
        );
        let mut expected = preferred;
        expected.staleness = Staleness::GrStale;
        assert_eq!(rib.get(&nlri("10.0.0.0/8")), Some(expected.view()));
    }

    /// RFC 4724 §4.2: "The Receiving Speaker MUST replace the stale routes by
    /// the routing updates received from the peer." A re-announcement is an
    /// ordinary insert of a fresh route; it replaces the stale entry.
    #[test]
    fn test_reannouncement_replaces_stale_route_with_fresh_one() {
        let mut rib: AdjRibIn<Ipv4Addr> = AdjRibIn::new(peer());
        rib.insert(route("10.0.0.0/8"));
        rib.mark_all_stale();

        let old = rib.insert(route("10.0.0.0/8")).expect("replaced");
        assert_eq!(old.view().staleness(), Staleness::GrStale);
        assert_eq!(
            rib.get(&nlri("10.0.0.0/8"))
                .map(super::super::route_ref::RouteRef::staleness),
            Some(Staleness::Fresh)
        );
    }

    /// RFC 4724 §4.2 marks the Adj-RIB-In's routes stale. A route the
    /// Loc-RIB shares must not change with it: the Loc-RIB candidate is
    /// replaced by re-classification, and until then keeps what it was.
    #[test]
    fn mark_all_stale_does_not_change_a_shared_route() {
        use crate::{LocRib, oracle::AlwaysReachable};

        let mut adj = AdjRibIn::new(PeerId::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        let mut loc = LocRib::new();
        let shared = SharedRoute::from(route("10.0.0.0/8"));
        adj.insert(shared.clone());
        let _ = loc.insert(adj.peer(), shared, &AlwaysReachable);
        let n = nlri("10.0.0.0/8");
        assert!(adj.get(&n).unwrap().ptr_eq(loc.best(&n).unwrap()));

        assert_eq!(adj.mark_all_stale(), 1);
        assert_eq!(adj.get(&n).unwrap().staleness(), Staleness::GrStale);
        assert_eq!(
            loc.best(&n).unwrap().staleness(),
            Staleness::Fresh,
            "Loc-RIB unchanged"
        );
    }

    /// A clone of the tables — what a management snapshot holds — shares
    /// their routes. Later changes in the live tables (a replacement with new
    /// attributes, as a policy re-evaluation installs, and GR stale marking)
    /// must not show through in the clone.
    #[test]
    fn a_held_clone_is_unchanged_by_later_mutations() {
        use crate::{LocRib, oracle::AlwaysReachable};
        use ironbgp_types::LocalPref;

        let peer = PeerId::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));
        let mut adj = AdjRibIn::new(peer);
        let mut loc = LocRib::new();
        let shared = SharedRoute::from(route("10.0.0.0/8"));
        adj.insert(shared.clone());
        let _ = loc.insert(peer, shared, &AlwaysReachable);

        let (held_adj, held_loc) = (adj.clone(), loc.clone());
        let n = nlri("10.0.0.0/8");

        let mut changed = loc.best(&n).unwrap().to_route();
        changed.local_pref = Some(LocalPref::new(300));
        let _ = loc.insert(peer, changed, &AlwaysReachable);
        adj.mark_all_stale();

        assert_eq!(
            loc.best(&n).unwrap().local_pref(),
            Some(LocalPref::new(300))
        );
        assert_eq!(adj.get(&n).unwrap().staleness(), Staleness::GrStale);
        assert_eq!(
            held_loc.best(&n).unwrap().local_pref(),
            None,
            "held Loc-RIB unchanged"
        );
        assert_eq!(
            held_adj.get(&n).unwrap().staleness(),
            Staleness::Fresh,
            "held Adj-RIB-In unchanged"
        );
    }
}
