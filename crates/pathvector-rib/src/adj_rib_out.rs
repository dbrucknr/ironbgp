use std::sync::Arc;

use hashbrown::{HashTable, hash_table::Entry};

use ipnetx::interfaces::IpAddress;
use pathvector_types::{AsPath, AsPathSegment, Nlri, PeerType};

use crate::{canonical::CanonicalNlri, peer::PeerId, route::Route};

/// Outcome of [`AdjRibOut::insert`].
///
/// The caller uses this to drive UPDATE/WITHDRAW decisions:
///
/// - [`Accepted`](InsertOutcome::Accepted) — the route was stored; send an
///   UPDATE if the inner value differs from what was advertised before, or a
///   new announcement if it is `None`.
/// - [`Filtered`](InsertOutcome::Filtered) — iBGP split horizon suppressed
///   the route (RFC 4271 §9.2).  If the inner value is `Some`, a previously
///   advertised route was removed and a WITHDRAW must be sent.
#[derive(Debug)]
pub enum InsertOutcome<A: IpAddress> {
    /// Route accepted and stored. Contains the route previously stored for
    /// this prefix, if any.
    Accepted(Option<Route<A>>),
    /// Route rejected by iBGP split horizon. Contains any previously stored
    /// route that was evicted and must be withdrawn from the peer.
    Filtered(Option<Route<A>>),
}

/// Per-peer outbound routing table — best routes after export policy.
///
/// `AdjRibOut` records what will be (or has been) advertised to a specific
/// peer. The caller reads best routes from [`LocRib`](crate::LocRib), applies
/// export policy (next-hop rewrite, community stripping, attribute
/// modification), and inserts the accepted routes here.
///
/// Maintaining a separate per-peer outbound table makes it straightforward
/// to compute route change messages: compare the new best route against what
/// is already in `AdjRibOut` — if it changed, send an UPDATE; if it was
/// removed, send a WITHDRAW.
///
/// # Prefix identity
///
/// Bits beyond the prefix length are irrelevant (RFC 4271 §4.3, RFC 4760 §5):
/// every method accepts any spelling of an NLRI, and stored routes and keys are
/// canonical, with those bits zero.
///
/// # iBGP split horizon
///
/// Routes learned from an iBGP peer are never re-advertised to another iBGP
/// peer (RFC 4271 §9.2). `AdjRibOut::insert` enforces this automatically:
/// when the receiving peer is `Internal` and the route's [`PeerType`] is also
/// `Internal`, the route is suppressed and [`InsertOutcome::Filtered`] is
/// returned instead of `Accepted`.
///
/// # Confederation segment stripping
///
/// When the receiving peer is `External`, `AS_CONFED_SEQUENCE` and
/// `AS_CONFED_SET` segments are stripped from the `AS_PATH` before the route
/// is stored (RFC 5065 §4.1 (c)(1) and §5).
///
/// # Shared `AS_PATH`s
///
/// A stored route whose `AS_PATH` equals that of the route stored before it
/// shares that route's `Arc<AsPath>` instead of keeping its own copy. A full
/// table exported with one attribute set then holds one path, not one per
/// prefix. The sharing is by value: what is stored and advertised is the same
/// as without it. `Arc<AsPath>` gives no mutable access while it is shared,
/// so a later change to one route's path (`Arc::make_mut`, or a new `Arc`)
/// leaves the others as they were.
///
/// # Examples
///
/// ```
/// use std::net::{IpAddr, Ipv4Addr};
/// use pathvector_rib::{AdjRibOut, InsertOutcome, PeerId, RouteBuilder};
/// use pathvector_types::{AsPath, Nlri, Origin, PeerType};
///
/// let peer = PeerId::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)));
/// let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(peer, PeerType::External);
///
/// let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
/// let outcome = rib.insert(RouteBuilder::new(nlri, Origin::Igp, AsPath::new()).build());
/// assert!(matches!(outcome, InsertOutcome::Accepted(None)));
/// assert_eq!(rib.len(), 1);
/// ```
#[derive(Clone)]
pub struct AdjRibOut<A: IpAddress> {
    peer: PeerId,
    peer_type: PeerType,
    /// The route reflector's `CLUSTER_ID`, set for Route Reflector
    /// destinations (RFC 4456). When set, the iBGP split-horizon check in
    /// [`insert`](AdjRibOut::insert) is bypassed: the caller has already
    /// enforced the correct split-horizon at the propagation level.
    cluster_id: Option<u32>,
    routes: RouteTable<A>,
    /// The `AS_PATH` stored by the last [`insert`](AdjRibOut::insert), shared
    /// with the next route whose path is equal (see [shared
    /// `AS_PATH`s](AdjRibOut#shared-as_paths)).
    last_as_path: Option<Arc<AsPath>>,
}

impl<A: IpAddress> AdjRibOut<A> {
    /// Creates an empty `AdjRibOut` for the given peer.
    #[must_use]
    pub fn new(peer: PeerId, peer_type: PeerType) -> Self {
        Self {
            peer,
            peer_type,
            cluster_id: None,
            routes: RouteTable::default(),
            last_as_path: None,
        }
    }

    /// Creates an `AdjRibOut` that bypasses iBGP split-horizon.
    ///
    /// Use this for peers that receive reflected routes in an RFC 4456 Route
    /// Reflector topology, passing the reflector's `CLUSTER_ID`. The caller is
    /// responsible for enforcing the correct RR split-horizon rules
    /// (non-client→non-client blocking) and for adding `ORIGINATOR_ID` and
    /// `CLUSTER_LIST` to reflected routes (RFC 4456 §8) before calling
    /// [`insert`](AdjRibOut::insert), which stores routes with those
    /// attributes as given.
    #[must_use]
    pub fn new_reflecting(peer: PeerId, peer_type: PeerType, cluster_id: u32) -> Self {
        Self {
            peer,
            peer_type,
            cluster_id: Some(cluster_id),
            routes: RouteTable::default(),
            last_as_path: None,
        }
    }

    /// Reserves room for at least `additional` more prefixes, so that filling
    /// the table, as the initial table dump of a session does, does not grow
    /// it step by step. Each growth step would hold the old and the new hash
    /// table at once.
    pub fn reserve(&mut self, additional: usize) {
        self.routes.reserve(additional);
    }

    /// Returns how many prefixes the table can hold without growing.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.routes.table.capacity()
    }

    /// Returns `true` if this table was created in RR reflecting mode.
    #[must_use]
    pub fn reflects(&self) -> bool {
        self.cluster_id.is_some()
    }

    /// Returns the reflector's `CLUSTER_ID` if this table was created in RR
    /// reflecting mode.
    #[must_use]
    pub fn cluster_id(&self) -> Option<u32> {
        self.cluster_id
    }

    /// Returns the peer this outbound table belongs to.
    #[must_use]
    pub fn peer(&self) -> PeerId {
        self.peer
    }

    /// Returns whether this peer is iBGP or eBGP.
    #[must_use]
    pub fn peer_type(&self) -> PeerType {
        self.peer_type
    }

    /// Whether iBGP split horizon keeps `route` out of this table: this peer
    /// and the route's source are both `Internal`, and this table does not
    /// reflect. [`insert`](Self::insert) returns [`InsertOutcome::Filtered`]
    /// for exactly these routes; a read that must predict it asks this.
    #[must_use]
    pub fn filters(&self, route: &Route<A>) -> bool {
        !self.reflects()
            && self.peer_type == PeerType::Internal
            && route.peer_type == PeerType::Internal
    }

    /// Inserts or replaces a route, enforcing iBGP split horizon and
    /// confederation segment stripping.
    ///
    /// Returns [`InsertOutcome::Filtered`] when iBGP split horizon suppresses
    /// the route (both this peer and the route source are `Internal`).  The
    /// inner `Option` carries any previously stored route that must now be
    /// withdrawn from the peer.
    ///
    /// Returns [`InsertOutcome::Accepted`] otherwise.  For eBGP peers,
    /// `AS_CONFED_SEQUENCE` and `AS_CONFED_SET` segments are stripped from the
    /// route's `AS_PATH` before it is stored (RFC 5065 §4.1 (c)(1), §5); a
    /// path that has none is kept as it is. The stored `AS_PATH` may be
    /// shared with other stored routes (see [shared
    /// `AS_PATH`s](AdjRibOut#shared-as_paths)).  The inner
    /// `Option` is the previous route for this prefix, if any.  The route is
    /// stored with its NLRI in canonical form (see [prefix
    /// identity](AdjRibOut#prefix-identity)).
    pub fn insert(&mut self, mut route: Route<A>) -> InsertOutcome<A> {
        let key = CanonicalNlri::new(route.nlri);
        route.nlri = key.nlri();
        if self.filters(&route) {
            return InsertOutcome::Filtered(self.routes.remove(key));
        }

        if self.peer_type == PeerType::External
            && route
                .as_path
                .segments()
                .iter()
                .any(AsPathSegment::is_confed)
        {
            route.as_path = Arc::new(route.as_path.strip_confed_segments());
        }
        self.share_as_path(&mut route.as_path);

        InsertOutcome::Accepted(self.routes.insert(route))
    }

    /// Replaces `path` with the last stored `AS_PATH` if the two are equal,
    /// and otherwise makes `path` the one the next route may share.
    ///
    /// Only the last path is kept: a table exported with one attribute set,
    /// or in runs of equal paths, shares fully, at the cost of one comparison
    /// per insert and no extra state to evict.
    fn share_as_path(&mut self, path: &mut Arc<AsPath>) {
        match &self.last_as_path {
            // `Arc`'s `==` compares the values, after a pointer check.
            Some(last) if last == path => *path = Arc::clone(last),
            _ => self.last_as_path = Some(Arc::clone(path)),
        }
    }

    /// Removes the route for a prefix and returns it, if present.
    ///
    /// A `Some` return value means a WITHDRAW message should be sent to the
    /// peer.
    pub fn withdraw(&mut self, nlri: &Nlri<A>) -> Option<Route<A>> {
        self.routes.remove(CanonicalNlri::new(*nlri))
    }

    /// Returns the route currently advertised for `nlri`, if any.
    #[must_use]
    pub fn get(&self, nlri: &Nlri<A>) -> Option<&Route<A>> {
        self.routes.get(CanonicalNlri::new(*nlri))
    }

    /// Iterates over all `(prefix, route)` pairs being advertised to this peer.
    pub fn routes(&self) -> impl Iterator<Item = (&Nlri<A>, &Route<A>)> {
        self.routes.table.iter().map(|route| (&route.nlri, route))
    }

    /// Returns the number of prefixes currently being advertised.
    #[must_use]
    pub fn len(&self) -> usize {
        self.routes.table.len()
    }

    /// Returns `true` if no routes are being advertised to this peer.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.routes.table.is_empty()
    }
}

/// Routes keyed by their own NLRI, which [`AdjRibOut::insert`] has made
/// canonical.
///
/// A map from [`CanonicalNlri`] to [`Route`] held every prefix twice, once as
/// the key and once in the route: 24 of the 120 bytes of an IPv6 bucket, 8
/// of IPv4's 96. Here the route is the key.
#[derive(Clone)]
struct RouteTable<A: IpAddress> {
    table: HashTable<Route<A>>,
    /// Non-cryptographic, as the maps of the other RIBs: the keys are not
    /// chosen by an attacker who can see the seed.
    hasher: ahash::RandomState,
}

impl<A: IpAddress> Default for RouteTable<A> {
    fn default() -> Self {
        Self {
            table: HashTable::new(),
            hasher: ahash::RandomState::new(),
        }
    }
}

impl<A: IpAddress> RouteTable<A> {
    fn get(&self, key: CanonicalNlri<A>) -> Option<&Route<A>> {
        let hash = self.hasher.hash_one(key.as_nlri());
        self.table.find(hash, |route| route.nlri == key.nlri())
    }

    /// Stores `route` under its NLRI, which must be canonical, and returns
    /// the route it replaces.
    fn insert(&mut self, route: Route<A>) -> Option<Route<A>> {
        debug_assert_eq!(route.nlri, CanonicalNlri::new(route.nlri).nlri());
        let Self { table, hasher } = self;
        let hash = hasher.hash_one(route.nlri);
        match table.entry(
            hash,
            |stored| stored.nlri == route.nlri,
            |stored| hasher.hash_one(stored.nlri),
        ) {
            Entry::Occupied(mut slot) => Some(std::mem::replace(slot.get_mut(), route)),
            Entry::Vacant(slot) => {
                slot.insert(route);
                None
            }
        }
    }

    fn remove(&mut self, key: CanonicalNlri<A>) -> Option<Route<A>> {
        let hash = self.hasher.hash_one(key.as_nlri());
        let slot = self
            .table
            .find_entry(hash, |route| route.nlri == key.nlri())
            .ok()?;
        Some(slot.remove().0)
    }

    fn reserve(&mut self, additional: usize) {
        let Self { table, hasher } = self;
        table.reserve(additional, |stored| hasher.hash_one(stored.nlri));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RouteBuilder;
    use pathvector_types::{AsPath, AsPathSegment, Asn, LocalPref, Origin};
    use std::net::{IpAddr, Ipv4Addr};

    fn ebgp_peer() -> PeerId {
        PeerId::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)))
    }

    fn ibgp_peer() -> PeerId {
        PeerId::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3)))
    }

    /// RFC 4456 §5: a route reflector advertises iBGP-learned routes to iBGP
    /// peers, so a reflecting table accepts what RFC 4271 §9.2 split horizon
    /// would otherwise filter. It stores the attributes as given.
    #[test]
    fn test_new_reflecting_bypasses_ibgp_split_horizon() {
        let mut rib: AdjRibOut<Ipv4Addr> =
            AdjRibOut::new_reflecting(ibgp_peer(), PeerType::Internal, 7);
        assert!(rib.reflects());
        assert_eq!(rib.cluster_id(), Some(7));
        let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
        let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
            .peer_type(PeerType::Internal)
            .build();
        assert!(matches!(rib.insert(route), InsertOutcome::Accepted(None)));
        assert_eq!(rib.get(&nlri).unwrap().cluster_list_len(), 0);

        let plain: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ibgp_peer(), PeerType::Internal);
        assert!(!plain.reflects());
        assert_eq!(plain.cluster_id(), None);
    }

    fn nlri(s: &str) -> Nlri<Ipv4Addr> {
        s.parse().unwrap()
    }

    fn ebgp_route(prefix: &str) -> Route<Ipv4Addr> {
        RouteBuilder::new(nlri(prefix), Origin::Igp, AsPath::new())
            .peer_type(PeerType::External)
            .build()
    }

    fn ibgp_route(prefix: &str) -> Route<Ipv4Addr> {
        RouteBuilder::new(nlri(prefix), Origin::Igp, AsPath::new())
            .peer_type(PeerType::Internal)
            .build()
    }

    // ── basic operations ──────────────────────────────────────────────────────

    #[test]
    fn test_adj_rib_out_new() {
        let rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        assert!(rib.is_empty());
        assert_eq!(rib.peer(), ebgp_peer());
        assert_eq!(rib.peer_type(), PeerType::External);
    }

    #[test]
    fn test_adj_rib_out_insert_and_get() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let n = nlri("10.0.0.0/8");
        rib.insert(ebgp_route("10.0.0.0/8"));
        assert!(rib.get(&n).is_some());
        assert_eq!(rib.len(), 1);
    }

    #[test]
    fn test_adj_rib_out_insert_returns_old() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let n = nlri("10.0.0.0/8");

        let outcome = rib.insert(RouteBuilder::new(n, Origin::Igp, AsPath::new()).build());
        assert!(matches!(outcome, InsertOutcome::Accepted(None)));

        let outcome = rib.insert(
            RouteBuilder::new(n, Origin::Igp, AsPath::new())
                .local_pref(LocalPref::new(200))
                .build(),
        );
        assert!(matches!(outcome, InsertOutcome::Accepted(Some(_))));
    }

    #[test]
    fn test_adj_rib_out_withdraw() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let n = nlri("10.0.0.0/8");
        rib.insert(ebgp_route("10.0.0.0/8"));

        let removed = rib.withdraw(&n);
        assert!(removed.is_some());
        assert!(rib.is_empty());
    }

    #[test]
    fn test_adj_rib_out_withdraw_absent() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        assert!(rib.withdraw(&nlri("10.0.0.0/8")).is_none());
    }

    #[test]
    fn test_adj_rib_out_routes_iterator() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        rib.insert(ebgp_route("10.0.0.0/8"));
        rib.insert(ebgp_route("192.168.0.0/16"));
        assert_eq!(rib.routes().count(), 2);
    }

    // ── iBGP split horizon (RFC 4271 §9.2) ───────────────────────────────────

    #[test]
    fn test_ibgp_route_not_advertised_to_ibgp_peer() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ibgp_peer(), PeerType::Internal);
        let outcome = rib.insert(ibgp_route("10.0.0.0/8"));
        assert!(matches!(outcome, InsertOutcome::Filtered(None)));
        assert!(rib.is_empty());
    }

    #[test]
    fn test_ibgp_split_horizon_evicts_previously_stored_route() {
        // A route was initially eBGP-learned (stored). The best route is now
        // iBGP-learned — the previously stored route must be withdrawn.
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ibgp_peer(), PeerType::Internal);
        let n = nlri("10.0.0.0/8");

        let prior = RouteBuilder::new(n, Origin::Igp, AsPath::new())
            .peer_type(PeerType::External)
            .build();
        rib.insert(prior);
        assert_eq!(rib.len(), 1);

        let outcome = rib.insert(ibgp_route("10.0.0.0/8"));
        assert!(matches!(outcome, InsertOutcome::Filtered(Some(_))));
        assert!(rib.is_empty()); // prior route evicted
    }

    #[test]
    fn test_ebgp_route_advertised_to_ibgp_peer() {
        // eBGP-learned routes may be sent to iBGP peers.
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ibgp_peer(), PeerType::Internal);
        let outcome = rib.insert(ebgp_route("10.0.0.0/8"));
        assert!(matches!(outcome, InsertOutcome::Accepted(_)));
        assert_eq!(rib.len(), 1);
    }

    #[test]
    fn test_ibgp_route_advertised_to_ebgp_peer() {
        // iBGP-learned routes may be sent to eBGP peers (no split horizon there).
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let outcome = rib.insert(ibgp_route("10.0.0.0/8"));
        assert!(matches!(outcome, InsertOutcome::Accepted(_)));
        assert_eq!(rib.len(), 1);
    }

    // ── confederation segment stripping (RFC 5065 §4.1 (c)(1), §5) ─────────

    #[test]
    fn test_confed_segments_stripped_for_ebgp_peer() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);

        let path = AsPath::from_segments(vec![
            AsPathSegment::ConfedSequence(vec![Asn::new(65100), Asn::new(65101)]),
            AsPathSegment::Sequence(vec![Asn::new(65001), Asn::new(65002)]),
        ]);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, path).build();
        rib.insert(route);

        let stored = rib.get(&nlri("10.0.0.0/8")).unwrap();
        // Confederation segments stripped; only the regular sequence remains.
        assert_eq!(stored.as_path.path_length(), 2);
        for seg in stored.as_path.segments() {
            assert!(
                !matches!(
                    seg,
                    AsPathSegment::ConfedSequence(_) | AsPathSegment::ConfedSet(_)
                ),
                "confed segment survived eBGP advertisement"
            );
        }
    }

    #[test]
    fn test_confed_segments_preserved_for_ibgp_peer() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ibgp_peer(), PeerType::Internal);

        let path = AsPath::from_segments(vec![
            AsPathSegment::ConfedSequence(vec![Asn::new(65100)]),
            AsPathSegment::Sequence(vec![Asn::new(65001)]),
        ]);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, path)
            .peer_type(PeerType::External)
            .build();
        rib.insert(route);

        let stored = rib.get(&nlri("10.0.0.0/8")).unwrap();
        // Confederation segments must survive for iBGP peers.
        let has_confed = stored
            .as_path
            .segments()
            .iter()
            .any(|s| matches!(s, AsPathSegment::ConfedSequence(_)));
        assert!(has_confed);
    }

    #[test]
    fn test_all_confed_path_stripped_to_empty_for_ebgp_peer() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);

        let path = AsPath::from_segments(vec![AsPathSegment::ConfedSequence(vec![
            Asn::new(65100),
            Asn::new(65101),
        ])]);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, path).build();
        rib.insert(route);

        let stored = rib.get(&nlri("10.0.0.0/8")).unwrap();
        assert_eq!(stored.as_path.path_length(), 0);
        assert!(stored.as_path.segments().is_empty());
    }

    #[test]
    fn test_no_confed_path_unmodified_for_ebgp_peer() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);

        let path = AsPath::from_sequence(vec![Asn::new(65001), Asn::new(65002)]);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, path).build();
        rib.insert(route);

        let stored = rib.get(&nlri("10.0.0.0/8")).unwrap();
        assert_eq!(stored.as_path.path_length(), 2);
    }

    // ── shared AS_PATHs ──────────────────────────────────────────────────────

    fn path_of(rib: &AdjRibOut<Ipv4Addr>, prefix: &str) -> Arc<AsPath> {
        Arc::clone(&rib.get(&nlri(prefix)).unwrap().as_path)
    }

    fn route_on(prefix: &str, path: AsPath) -> Route<Ipv4Addr> {
        RouteBuilder::new(nlri(prefix), Origin::Igp, path)
            .peer_type(PeerType::External)
            .build()
    }

    fn confed_path() -> AsPath {
        AsPath::from_segments(vec![
            AsPathSegment::ConfedSequence(vec![Asn::new(65100)]),
            AsPathSegment::Sequence(vec![Asn::new(65001)]),
        ])
    }

    /// Two routes whose paths are equal but separately allocated are stored
    /// on one allocation; a path with no confederation segment to strip is
    /// stored as given, not copied.
    #[test]
    fn test_equal_paths_share_one_allocation() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let first = route_on("10.0.0.0/8", AsPath::from_sequence(vec![Asn::new(65001)]));
        let given = Arc::clone(&first.as_path);
        rib.insert(first);
        rib.insert(route_on(
            "192.168.0.0/16",
            AsPath::from_sequence(vec![Asn::new(65001)]),
        ));

        assert!(Arc::ptr_eq(&path_of(&rib, "10.0.0.0/8"), &given));
        assert!(Arc::ptr_eq(&path_of(&rib, "192.168.0.0/16"), &given));
    }

    /// Sharing is by value: unequal paths are stored as they are, whatever the
    /// order of insertion, and a path is shared again after another.
    #[test]
    fn test_unequal_paths_are_not_shared() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let a = AsPath::from_sequence(vec![Asn::new(65001)]);
        let b = AsPath::from_sequence(vec![Asn::new(65001), Asn::new(65002)]);
        rib.insert(route_on("10.0.0.0/8", a.clone()));
        rib.insert(route_on("10.1.0.0/16", b.clone()));
        rib.insert(route_on("10.2.0.0/16", a.clone()));
        rib.insert(route_on("10.3.0.0/16", a.clone()));

        assert_eq!(*path_of(&rib, "10.0.0.0/8"), a);
        assert_eq!(*path_of(&rib, "10.1.0.0/16"), b);
        assert_eq!(*path_of(&rib, "10.2.0.0/16"), a);
        assert!(Arc::ptr_eq(
            &path_of(&rib, "10.2.0.0/16"),
            &path_of(&rib, "10.3.0.0/16")
        ));
    }

    /// RFC 5065 §4.1 (c)(1): toward a peer outside the confederation,
    /// confederation segments "MUST be removed from the `AS_PATH` attribute";
    /// §5: "A BGP speaker MUST NOT transmit updates containing `AS_CONFED_SET`
    /// or `AS_CONFED_SEQUENCE` attributes to peers that are not members of the
    /// local confederation." The stripped path is a new one: the input, which
    /// the Loc-RIB may still hold, keeps its segments.
    #[test]
    fn test_stripped_path_is_not_shared_with_its_input() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let input = route_on("10.0.0.0/8", confed_path());
        let given = Arc::clone(&input.as_path);
        rib.insert(input);

        let stored = path_of(&rib, "10.0.0.0/8");
        assert!(!Arc::ptr_eq(&stored, &given));
        assert_eq!(*stored, AsPath::from_sequence(vec![Asn::new(65001)]));
        assert_eq!(*given, confed_path());

        // A path that needs no stripping and equals the stripped one shares it.
        rib.insert(route_on(
            "10.1.0.0/16",
            AsPath::from_sequence(vec![Asn::new(65001)]),
        ));
        assert!(Arc::ptr_eq(&path_of(&rib, "10.1.0.0/16"), &stored));
    }

    /// Toward an internal peer nothing is stripped (RFC 5065 §4.1 (a)), so the
    /// stored path is the given one, segments and allocation both.
    #[test]
    fn test_confed_path_stored_as_given_for_ibgp_peer() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ibgp_peer(), PeerType::Internal);
        let input = route_on("10.0.0.0/8", confed_path());
        let given = Arc::clone(&input.as_path);
        rib.insert(input);
        assert!(Arc::ptr_eq(&path_of(&rib, "10.0.0.0/8"), &given));
        assert_eq!(*path_of(&rib, "10.0.0.0/8"), confed_path());
    }

    /// Changing one stored route's path, as the outbound transforms do with
    /// `Arc::make_mut`, gives that copy its own path and leaves the routes
    /// sharing the old one as they were.
    #[test]
    fn test_changing_a_shared_path_leaves_the_others() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let path = AsPath::from_sequence(vec![Asn::new(65001)]);
        rib.insert(route_on("10.0.0.0/8", path.clone()));
        rib.insert(route_on("10.1.0.0/16", path.clone()));

        let mut copy = rib.get(&nlri("10.0.0.0/8")).unwrap().clone();
        Arc::make_mut(&mut copy.as_path).prepend(Asn::new(65000));
        assert_eq!(copy.as_path.path_length(), 2);
        assert_eq!(*path_of(&rib, "10.0.0.0/8"), path);
        assert_eq!(*path_of(&rib, "10.1.0.0/16"), path);

        // Stored back, the changed path is stored as it is.
        rib.insert(copy);
        assert_eq!(path_of(&rib, "10.0.0.0/8").path_length(), 2);
        assert_eq!(*path_of(&rib, "10.1.0.0/16"), path);
    }

    /// `reserve` makes room up front: filling the table to it does not grow
    /// it again.
    #[test]
    fn test_reserve_holds_the_table_without_growing() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        rib.reserve(1000);
        let capacity = rib.capacity();
        assert!(capacity >= 1000);
        for i in 0..1000_u32 {
            let n = Nlri::new(Ipv4Addr::from(0x0a00_0000 + (i << 8)), 24).unwrap();
            rib.insert(RouteBuilder::new(n, Origin::Igp, AsPath::new()).build());
        }
        assert_eq!(rib.len(), 1000);
        assert_eq!(rib.capacity(), capacity);
    }

    // ── RFC 5065: ConfedMember is neither Internal nor External ──────────────

    fn confed_peer() -> PeerId {
        PeerId::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 4)))
    }

    #[test]
    fn test_confed_member_to_confed_member_not_split_horizoned() {
        // RFC 5065 §2: confederations replace full-mesh iBGP with
        // inter-Member-AS relaying, so ConfedMember-to-ConfedMember must
        // NOT be split-horizoned the way Internal-to-Internal is — the
        // split-horizon guard's `PeerType::Internal` checks must stay
        // scoped to literal `Internal`, not widen to include ConfedMember.
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(confed_peer(), PeerType::ConfedMember);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .peer_type(PeerType::ConfedMember)
            .build();
        let outcome = rib.insert(route);
        assert!(
            matches!(outcome, InsertOutcome::Accepted(_)),
            "ConfedMember-to-ConfedMember must not be split-horizon filtered"
        );
        assert!(!rib.is_empty());
    }

    #[test]
    fn test_confed_segments_preserved_for_confed_member_peer() {
        // The eBGP-only strip gate (`peer_type == External`) must exclude
        // ConfedMember — confed segments stay intact when relaying between
        // fellow Member-ASes.
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(confed_peer(), PeerType::ConfedMember);

        let path = AsPath::from_segments(vec![
            AsPathSegment::ConfedSequence(vec![Asn::new(65100)]),
            AsPathSegment::Sequence(vec![Asn::new(65001)]),
        ]);
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, path)
            .peer_type(PeerType::ConfedMember)
            .build();
        rib.insert(route);

        let stored = rib.get(&nlri("10.0.0.0/8")).unwrap();
        let has_confed = stored
            .as_path
            .segments()
            .iter()
            .any(|s| matches!(s, AsPathSegment::ConfedSequence(_)));
        assert!(has_confed, "confed segment stripped for ConfedMember peer");
    }
}
