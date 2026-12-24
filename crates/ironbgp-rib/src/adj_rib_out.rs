use std::{net::Ipv4Addr, sync::Arc};

use ipnetx::interfaces::IpAddress;
use ironbgp_types::{AsPath, AsPathSegment, LocalPref, Med, NextHop, Nlri, Origin, PeerType};

#[cfg(test)]
use crate::mutants::AttrField;
use crate::{
    canonical::CanonicalNlri,
    growing::{GrowingMap, GrowingTable},
    mutants::{Mutant, active},
    peer::PeerId,
    route::{RareAttrs, Route, Staleness},
};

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
    /// Route accepted and stored, and it is the route the peer already
    /// holds: the change before it was never sent ([what the peer
    /// holds](AdjRibOut#what-the-peer-holds)). Nothing is owed. Contains the
    /// route previously stored for this prefix, if any.
    Held(Option<Route<A>>),
}

/// What a peer is owed for a prefix ([`AdjRibOut::owes`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owes {
    /// The peer holds what the table holds.
    Nothing,
    /// An announcement of the stored route.
    Announcement,
    /// A withdrawal: the peer holds a route and the table has none.
    Withdrawal,
}

/// What a peer is owed for one prefix: the difference between what the
/// [`AdjRibOut`] holds for it and what the peer was last sent (see [what the
/// peer holds](AdjRibOut#what-the-peer-holds)).
#[derive(Debug)]
pub enum Owed<A: IpAddress> {
    /// The stored route, which the peer has not been sent.
    Announce(Route<A>),
    /// A withdrawal: nothing is stored, and the peer holds a route.
    Withdraw,
    /// Nothing: the peer holds what is stored, or nothing and nothing is.
    Nothing,
}

/// What [`AdjRibOut::owe_stale_withdrawal`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleWithdrawal {
    /// A withdrawal is now owed: the peer may hold the prefix stale.
    Owed,
    /// Nothing changed: the table stores a route for the prefix, or already
    /// owes its withdrawal.
    Unneeded,
    /// Nothing changed: no window is open ([`AdjRibOut::open_stale_window`]).
    Closed,
    /// Nothing changed: the window owes as many withdrawals as it may. The peer
    /// keeps the stale route until End-of-RIB removes it, if End-of-RIB comes
    /// (see [routes the peer may hold stale](AdjRibOut#routes-the-peer-may-hold-stale)).
    Full(StaleDeferred),
}

/// A withdrawal [`AdjRibOut::owe_stale_withdrawal`] left to End-of-RIB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleDeferred {
    /// The first this window: the time to say so.
    pub first: bool,
    /// Counted in [`AdjRibOut::stale_deferred`]: the first time this window
    /// for this prefix, or any time once [`DEFERRED_SEEN_MOST`] prefixes have
    /// been.
    pub counted: bool,
}

/// The most prefixes a window remembers as deferred, so that each is counted
/// once ([`StaleDeferred::counted`]). Past it, every request is counted: the count
/// may then exceed the prefixes, never fall short of them.
pub const DEFERRED_SEEN_MOST: usize = 4096;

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
/// # Shared attribute sets
///
/// A stored route is its NLRI and a pointer to its attribute set: every
/// field of [`Route`] but the NLRI and `received_at`. Routes
/// whose sets are equal in every field share one allocation, so a full table
/// exported with one attribute set costs a pointer per prefix, not a copy of
/// the route (ADR-084). The table counts the routes that use each set and
/// frees a set when the last of them is replaced or withdrawn:
/// [`attribute_sets`](Self::attribute_sets) is never more than
/// [`len`](Self::len). Like the shared `AS_PATH`s, the sharing changes
/// storage only: [`get`](Self::get) returns the route as it was stored, and a
/// set is never shared by routes that differ in any field it has. When a route
/// was received is not kept: it is not advertised, and it would keep apart
/// routes alike in every attribute. A route read back has `received_at` 0
/// (ADR-113).
///
/// A set is the table's own; a route read out of it is a copy, and changing
/// that copy changes nothing stored.
///
/// # What the peer holds
///
/// The table is what the peer is to hold. It also knows what the peer does
/// hold, which differs only for prefixes changed since they were last sent:
/// each stored route says whether the peer has been sent it
/// ([`sent`](Self::sent) records that, once the UPDATE is accepted), and a
/// prefix whose sent route was replaced or withdrawn keeps that route aside
/// until the change goes out. So a change back to the route the peer holds,
/// before the change away from it was sent, owes nothing
/// ([`InsertOutcome::Held`], [`owed`](Self::owed)). RFC 4271 §9.2: "A BGP
/// speaker SHOULD NOT advertise a given feasible BGP route from its
/// Adj-RIB-Out if it would produce an UPDATE message containing the same BGP
/// route as was previously advertised." Nor is a withdrawal owed for a prefix
/// the peer was never sent. "The same" is [`Route::advertises_same`].
///
/// The flag costs no memory (it fits in a stored route's padding: 16 bytes
/// an entry for IPv4, 32 for IPv6, as before). A route kept aside is its
/// prefix and a pointer to its shared attribute set, one per prefix changed
/// since it was last sent while the peer held a route: at most one per
/// prefix, freed when the change is sent, or undone. A set kept aside stays
/// allocated until then.
///
/// # Routes the peer may hold stale
///
/// After a session is lost, a peer that keeps our routes for Graceful Restart
/// holds them stale until End-of-RIB (RFC 4724 §4.2: "The Receiving Speaker
/// MUST replace the stale routes by the routing updates received from the
/// peer. Once the End-of-RIB marker for an address family is received from
/// the peer, it MUST immediately remove any routes from the peer that are
/// still marked as stale"). This table is made empty for the new session and
/// knows nothing of them. While a window is open
/// ([`open_stale_window`](Self::open_stale_window)), the caller may say that
/// the peer may hold a prefix stale ([`owe_stale_withdrawal`](Self::owe_stale_withdrawal)):
/// a withdrawal is then owed for it, as for a route the peer was sent, until
/// one is sent or the prefix is announced, and the peer is taken to hold a
/// route for it ([`peer_holds`](Self::peer_holds)). Such a route never
/// settles a change back ([`InsertOutcome::Held`]): this table does not know
/// its attributes, and a stale route must be replaced by an UPDATE to stop
/// being stale. At most the window's bound are owed at once, one entry each,
/// freed as each is sent; closing the window (End-of-RIB) owes no more, and
/// those still owed go as they are, harmless at a peer that holds nothing
/// (RFC 4271 §9).
///
/// # Examples
///
/// ```
/// use std::net::{IpAddr, Ipv4Addr};
/// use ironbgp_rib::{AdjRibOut, InsertOutcome, PeerId, RouteBuilder};
/// use ironbgp_types::{AsPath, Nlri, Origin, PeerType};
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
    /// The attribute sets the stored routes use, each once (see [shared
    /// attribute sets](AdjRibOut#shared-attribute-sets)).
    sets: AttrSets,
    /// The `AS_PATH` stored by the last [`insert`](AdjRibOut::insert), shared
    /// with the next route whose path is equal (see [shared
    /// `AS_PATH`s](AdjRibOut#shared-as_paths)).
    last_as_path: Option<Arc<AsPath>>,
    /// The route the peer holds, for each prefix changed since it was last
    /// sent while the peer held one (see [what the peer
    /// holds](AdjRibOut#what-the-peer-holds)).
    held: GrowingMap<Nlri<A>, Aside>,
    /// Prefixes the peer may hold stale from an earlier session, each owed a
    /// withdrawal (see [routes the peer may hold
    /// stale](AdjRibOut#routes-the-peer-may-hold-stale)). None is stored or
    /// in `held`.
    stale: GrowingMap<Nlri<A>, ()>,
    /// The most `stale` may hold while the window is open; `None` once it is
    /// closed, or before it is opened.
    stale_most: Option<usize>,
    /// The prefixes this window left to End-of-RIB, up to
    /// [`DEFERRED_SEEN_MOST`], and how many it counted ([`StaleDeferred`]).
    deferred: GrowingMap<Nlri<A>, ()>,
    deferred_count: u64,
    /// A ROUTE-REFRESH is waiting to be answered, or its pass is under way
    /// ([`begin_refresh`](Self::begin_refresh)).
    refreshing: bool,
    /// How many ROUTE-REFRESHes have been answered: an [`Aside`] older than
    /// the last never settles.
    refreshes: u64,
}

/// The route a peer holds for a prefix, kept while a change to it is owed
/// (see [what the peer holds](AdjRibOut#what-the-peer-holds)): its
/// attribute set, shared, not a copy. A set kept here is not counted as
/// used ([`AttrSets`]): it stays allocated until the change is sent, even if
/// no stored route uses it any more.
#[derive(Clone)]
struct Aside {
    attrs: Arc<Shared>,
    /// A ROUTE-REFRESH owes the route again ([`AdjRibOut::resend`]): a
    /// change back to it is still owed, so it never settles.
    resend: bool,
    /// [`AdjRibOut::refreshes`] when it was kept aside.
    refreshes: u64,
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
            sets: AttrSets::default(),
            last_as_path: None,
            held: GrowingMap::new(),
            stale: GrowingMap::new(),
            stale_most: None,
            deferred: GrowingMap::new(),
            deferred_count: 0,
            refreshing: false,
            refreshes: 0,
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
            sets: AttrSets::default(),
            last_as_path: None,
            held: GrowingMap::new(),
            stale: GrowingMap::new(),
            stale_most: None,
            deferred: GrowingMap::new(),
            deferred_count: 0,
            refreshing: false,
            refreshes: 0,
        }
    }

    /// Returns how many prefixes the table can hold before one of its
    /// segments grows or splits (see [`GrowingTable`]). O(segments).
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
            return InsertOutcome::Filtered(self.remove(key));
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

        let (nlri, attrs) = Attrs::split(route);
        // Interned before the replaced route is released, so a route stored
        // again with the same attributes never frees the set it keeps.
        let attrs = self.sets.intern(attrs);
        let Self {
            routes,
            sets,
            held,
            refreshing,
            refreshes,
            ..
        } = self;
        let settling = (!*refreshing).then_some(*refreshes);
        let Some(stored) = routes.get_mut(key) else {
            // The peer holds nothing for the prefix, or what `held` keeps.
            let settled = settles(held, nlri, &attrs, settling);
            routes.insert_new(Stored {
                nlri,
                attrs,
                sent: settled,
            });
            return if settled {
                InsertOutcome::Held(None)
            } else {
                InsertOutcome::Accepted(None)
            };
        };
        let replaced = std::mem::replace(&mut stored.attrs, attrs);
        let prev = replaced.attrs.route(nlri);
        let same = Arc::ptr_eq(&replaced, &stored.attrs)
            || prev.advertises_same(&stored.attrs.attrs.route(nlri));
        sets.release(&replaced);
        if same {
            // Nothing the peer would see changed: it holds what it held.
            return InsertOutcome::Accepted(Some(prev));
        }
        if stored.sent {
            held.insert(
                nlri,
                Aside {
                    attrs: Arc::clone(&replaced),
                    resend: false,
                    refreshes: *refreshes,
                },
            );
            stored.sent = false;
        } else if settles(held, nlri, &stored.attrs, settling) {
            stored.sent = true;
            return InsertOutcome::Held(Some(prev));
        }
        InsertOutcome::Accepted(Some(prev))
    }

    /// Removes the route stored under `key` and returns it, if present. If
    /// the peer holds it, it is kept aside until the withdrawal is sent.
    fn remove(&mut self, key: CanonicalNlri<A>) -> Option<Route<A>> {
        let stored = self.routes.remove(key)?;
        if stored.sent {
            self.held.insert(
                stored.nlri,
                Aside {
                    attrs: Arc::clone(&stored.attrs),
                    resend: false,
                    refreshes: self.refreshes,
                },
            );
        }
        Some(self.release(stored))
    }

    /// Records that the peer has been sent what this table holds for `nlri`:
    /// the UPDATE that carries it was accepted (see [what the peer
    /// holds](AdjRibOut#what-the-peer-holds)).
    pub fn sent(&mut self, nlri: &Nlri<A>) {
        let key = CanonicalNlri::new(*nlri);
        if let Some(stored) = self.routes.get_mut(key) {
            stored.sent = true;
        }
        if !self.held.is_empty() {
            self.held.remove(&key.nlri());
        }
        if !self.stale.is_empty() {
            self.stale.remove(&key.nlri());
        }
    }

    /// Owes the peer the stored route for `nlri` again, although it holds it:
    /// a ROUTE-REFRESH (RFC 2918 §4: "re-advertise to that peer the
    /// Adj-RIB-Out"). Owed until sent, even if the prefix changes and changes
    /// back meanwhile: also when a change is pending, even the withdrawal of
    /// a route this table has no more, so that a change back to the route the
    /// peer holds does not cancel the refresh.
    pub fn resend(&mut self, nlri: &Nlri<A>) {
        let key = CanonicalNlri::new(*nlri);
        let Some(stored) = self.routes.get_mut(key) else {
            if let Some(aside) = self.held.get_mut(&key.nlri()) {
                aside.resend = true;
            }
            return;
        };
        if stored.sent {
            stored.sent = false;
            self.held.insert(
                key.nlri(),
                Aside {
                    attrs: Arc::clone(&stored.attrs),
                    resend: true,
                    refreshes: self.refreshes,
                },
            );
        } else if let Some(aside) = self.held.get_mut(&key.nlri()) {
            aside.resend = true;
        }
    }

    /// The peer asked for the table again (ROUTE-REFRESH, RFC 2918 §4). Until
    /// [`end_refresh`](Self::end_refresh), a change back to the route the peer
    /// holds is sent, not settled; so is a later change back to a route kept
    /// aside before then. The pass that answers visits the routes there are:
    /// one withdrawn when it goes by, its withdrawal not yet sent, is not
    /// among them, and [`resend`](Self::resend) is never called for it. Were
    /// it then to settle, the peer would be sent nothing for the prefix.
    /// Costs no work per route.
    pub fn begin_refresh(&mut self) {
        self.refreshing = true;
    }

    /// The pass that answers the last ROUTE-REFRESH has visited every route.
    pub fn end_refresh(&mut self) {
        if std::mem::take(&mut self.refreshing) {
            self.refreshes += 1;
        }
    }

    /// What the peer is owed for `nlri` (see [what the peer
    /// holds](AdjRibOut#what-the-peer-holds)).
    #[must_use]
    pub fn owed(&self, nlri: &Nlri<A>) -> Owed<A> {
        let key = CanonicalNlri::new(*nlri);
        if active(Mutant::StaleShadowsRoute) && self.stale.contains_key(&key.nlri()) {
            return Owed::Withdraw;
        }
        match self.routes.get(key) {
            Some(stored) if stored.sent => Owed::Nothing,
            Some(stored) => Owed::Announce(stored.route()),
            None if self.held.contains_key(&key.nlri()) || self.stale.contains_key(&key.nlri()) => {
                Owed::Withdraw
            }
            None => Owed::Nothing,
        }
    }

    /// [`owed`](Self::owed), without the route.
    #[must_use]
    pub fn owes(&self, nlri: &Nlri<A>) -> Owes {
        let key = CanonicalNlri::new(*nlri);
        if active(Mutant::StaleShadowsRoute) && self.stale.contains_key(&key.nlri()) {
            return Owes::Withdrawal;
        }
        match self.routes.get(key) {
            Some(stored) if stored.sent => Owes::Nothing,
            Some(_) => Owes::Announcement,
            None if self.held.contains_key(&key.nlri()) || self.stale.contains_key(&key.nlri()) => {
                Owes::Withdrawal
            }
            None => Owes::Nothing,
        }
    }

    /// Whether the peer holds a route for `nlri`, the stored one or an older
    /// one (see [what the peer holds](AdjRibOut#what-the-peer-holds)). A
    /// route it may hold stale counts only while the window is open: once
    /// End-of-RIB has gone, the peer has removed it (RFC 4724 §4.2), though
    /// its withdrawal may still be owed, and goes, to no effect.
    #[must_use]
    pub fn peer_holds(&self, nlri: &Nlri<A>) -> bool {
        let key = CanonicalNlri::new(*nlri);
        let stale_held = (self.stale_most.is_some() || active(Mutant::StaleHeldPastWindow))
            && self.stale.contains_key(&key.nlri());
        self.routes.get(key).is_some_and(|stored| stored.sent)
            || self.held.contains_key(&key.nlri())
            || stale_held
    }

    /// Opens the window in which the peer may hold routes stale from an
    /// earlier session (see [routes the peer may hold
    /// stale](AdjRibOut#routes-the-peer-may-hold-stale)): until it closes, at
    /// most `most` withdrawals of such routes are owed at once.
    pub fn open_stale_window(&mut self, most: usize) {
        self.stale_most = Some(most);
    }

    /// Closes the window: the peer has been sent End-of-RIB, and holds no
    /// route stale any more. The withdrawals still owed stay owed until sent.
    /// Returns how many withdrawals the window left to End-of-RIB
    /// ([`stale_deferred`](Self::stale_deferred)).
    pub fn close_stale_window(&mut self) -> u64 {
        self.stale_most = None;
        self.deferred = GrowingMap::new();
        std::mem::take(&mut self.deferred_count)
    }

    /// How many withdrawals the open window has left to End-of-RIB, each
    /// prefix once ([`StaleDeferred::counted`]).
    #[must_use]
    pub fn stale_deferred(&self) -> u64 {
        self.deferred_count
    }

    /// Whether the window is open ([`open_stale_window`](Self::open_stale_window)).
    #[must_use]
    pub fn stale_window(&self) -> bool {
        self.stale_most.is_some()
    }

    /// The open window's bound: the most withdrawals it owes at once.
    #[must_use]
    pub fn stale_window_bound(&self) -> Option<usize> {
        self.stale_most
    }

    /// The peer may hold `nlri` stale, and the table has no route for it: owes
    /// its withdrawal, if the window is open and has room (see [routes the
    /// peer may hold stale](AdjRibOut#routes-the-peer-may-hold-stale)).
    pub fn owe_stale_withdrawal(&mut self, nlri: &Nlri<A>) -> StaleWithdrawal {
        let key = CanonicalNlri::new(*nlri);
        let Some(most) = self.stale_most else {
            return StaleWithdrawal::Closed;
        };
        if self.routes.get(key).is_some()
            || self.held.contains_key(&key.nlri())
            || self.stale.contains_key(&key.nlri())
        {
            return StaleWithdrawal::Unneeded;
        }
        if self.stale.len() >= most {
            let first = self.deferred_count == 0;
            let counted = if self.deferred.contains_key(&key.nlri()) {
                false
            } else {
                if self.deferred.len() < DEFERRED_SEEN_MOST {
                    self.deferred.insert(key.nlri(), ());
                }
                true
            };
            if counted {
                self.deferred_count += 1;
            }
            return StaleWithdrawal::Full(StaleDeferred { first, counted });
        }
        self.stale.insert(key.nlri(), ());
        StaleWithdrawal::Owed
    }

    /// How many withdrawals of routes the peer may hold stale are owed.
    #[must_use]
    pub fn stale_owed(&self) -> usize {
        self.stale.len()
    }

    /// The number of prefixes whose route the peer holds is kept aside
    /// until a change to it is sent (see [what the peer
    /// holds](AdjRibOut#what-the-peer-holds)).
    #[must_use]
    pub fn held_aside(&self) -> usize {
        self.held.len()
    }

    /// The route `stored` holds, once it has left the table: its attribute
    /// set loses a user, and is freed if that was the last.
    fn release(&mut self, stored: Stored<A>) -> Route<A> {
        let route = stored.route();
        let Stored { attrs, .. } = stored;
        self.sets.release(&attrs);
        route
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
        self.remove(CanonicalNlri::new(*nlri))
    }

    /// Returns the route currently advertised for `nlri`, if any.
    ///
    /// A copy: the stored route is a prefix and a shared attribute set (see
    /// [shared attribute sets](AdjRibOut#shared-attribute-sets)), and the
    /// copy is built from them. It costs a copy of the set's fields and a
    /// reference count on each of its `AS_PATH` and rare attributes.
    #[must_use]
    pub fn get(&self, nlri: &Nlri<A>) -> Option<Route<A>> {
        self.routes
            .get(CanonicalNlri::new(*nlri))
            .map(Stored::route)
    }

    /// Whether a route is stored for `nlri`.
    #[must_use]
    pub fn contains(&self, nlri: &Nlri<A>) -> bool {
        self.routes.get(CanonicalNlri::new(*nlri)).is_some()
    }

    /// Iterates over all `(prefix, route)` pairs being advertised to this
    /// peer, each route a copy as from [`get`](Self::get).
    pub fn routes(&self) -> impl Iterator<Item = (&Nlri<A>, Route<A>)> {
        self.routes
            .table
            .iter()
            .map(|stored| (&stored.nlri, stored.route()))
    }

    /// The number of distinct attribute sets the stored routes use: at most
    /// [`len`](Self::len), and one for a table exported with one attribute
    /// set (see [shared attribute sets](AdjRibOut#shared-attribute-sets)).
    #[must_use]
    pub fn attribute_sets(&self) -> usize {
        self.sets.sets.len()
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

/// Everything a stored route holds but its NLRI: its attributes and what
/// bookkeeping is kept. Routes with equal sets share one (see [shared attribute
/// sets](AdjRibOut#shared-attribute-sets)).
///
/// Equality is `Route`'s, field by field, less the NLRI and the time of
/// receipt, which is not kept: sharing a set between two routes never changes
/// what either reads back.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Attrs {
    origin: Origin,
    as_path: Arc<AsPath>,
    next_hop: Option<NextHop>,
    local_pref: Option<LocalPref>,
    med: Option<Med>,
    peer_type: PeerType,
    peer_bgp_id: Option<Ipv4Addr>,
    rare: Option<Arc<RareAttrs>>,
    staleness: Staleness,
}

impl Attrs {
    /// `route`'s NLRI and the rest of it.
    fn split<A: IpAddress>(route: Route<A>) -> (Nlri<A>, Self) {
        // Destructured so that a new field of `Route` must be placed here.
        let Route {
            nlri,
            origin,
            as_path,
            next_hop,
            local_pref,
            med,
            peer_type,
            // Not advertised, and nothing reads it from here (ADR-113).
            received_at: _,
            peer_bgp_id,
            rare,
            staleness,
        } = route;
        let attrs = Self {
            origin,
            as_path,
            next_hop,
            local_pref,
            med,
            peer_type,
            peer_bgp_id,
            rare,
            staleness,
        };
        (nlri, attrs)
    }

    /// The route for `nlri` with these attributes: what [`split`](Self::split)
    /// took apart, less the time of receipt.
    fn route<A: IpAddress>(&self, nlri: Nlri<A>) -> Route<A> {
        let Self {
            origin,
            as_path,
            next_hop,
            local_pref,
            med,
            peer_type,
            peer_bgp_id,
            rare,
            staleness,
        } = self;
        Route {
            nlri,
            origin: *origin,
            as_path: Arc::clone(as_path),
            next_hop: *next_hop,
            local_pref: *local_pref,
            med: *med,
            peer_type: *peer_type,
            received_at: 0,
            peer_bgp_id: *peer_bgp_id,
            rare: rare.clone(),
            staleness: *staleness,
        }
    }

    /// Whether `self` and `other` may share one set: equal in every field.
    fn same(&self, other: &Self) -> bool {
        #[cfg(test)]
        if let Some(field) = crate::mutants::intern_key_ignores() {
            return self.without(field) == other.without(field);
        }
        self == other
    }

    /// For [`Mutant::InternKeyIgnores`]: the set with `field` as every other
    /// set has it.
    #[cfg(test)]
    fn without(&self, field: AttrField) -> Self {
        let mut set = self.clone();
        match field {
            AttrField::Origin => set.origin = Origin::Igp,
            AttrField::AsPath => set.as_path = Arc::default(),
            AttrField::NextHop => set.next_hop = None,
            AttrField::LocalPref => set.local_pref = None,
            AttrField::Med => set.med = None,
            AttrField::PeerType => set.peer_type = PeerType::Local,
            AttrField::PeerBgpId => set.peer_bgp_id = None,
            AttrField::Rare => set.rare = None,
            AttrField::Staleness => set.staleness = Staleness::Fresh,
        }
        set
    }
}

/// An attribute set as the routes using it point to it, with its hash, so
/// that releasing it finds its entry without hashing the set again.
#[derive(Debug)]
struct Shared {
    attrs: Attrs,
    hash: u64,
}

/// One entry of [`AttrSets`]: a set and how many stored routes use it.
#[derive(Debug, Clone)]
struct Set {
    shared: Arc<Shared>,
    users: usize,
}

/// The attribute sets an [`AdjRibOut`]'s routes use, each once, with a
/// count of the routes that use it.
///
/// Every stored route counts once toward its set: [`intern`](Self::intern)
/// counts a route stored and [`release`](Self::release) one that leaves the
/// table, by replacement or withdrawal. A set whose count reaches zero is
/// removed at once, so the sets held are exactly those some stored route
/// uses. The counts are the table's own, not the `Arc`'s: a set's `Arc`
/// never leaves the table (a route read out is a copy of its fields), and a
/// cloned table keeps its own counts.
///
/// A [`GrowingTable`], like the routes' own table, so that no insert moves
/// more than a segment of sets when the table grows (ADR-071): a table with
/// as many sets as routes costs a lock hold no more than one with one set.
#[derive(Clone)]
struct AttrSets {
    sets: GrowingTable<Set>,
    /// Non-cryptographic: a peer can choose attributes but not see the seed,
    /// and a set's cost is bounded by the routes that use it.
    hasher: ahash::RandomState,
}

impl Default for AttrSets {
    fn default() -> Self {
        #[cfg(test)]
        let sets = if active(Mutant::AttrSetsInOneTable) {
            GrowingTable::one_table()
        } else {
            GrowingTable::new()
        };
        #[cfg(not(test))]
        let sets = GrowingTable::new();
        Self {
            sets,
            hasher: ahash::RandomState::new(),
        }
    }
}

impl AttrSets {
    fn hash(&self, attrs: &Attrs) -> u64 {
        #[cfg(test)]
        if let Some(field) = crate::mutants::intern_key_ignores() {
            return self.hasher.hash_one(attrs.without(field));
        }
        self.hasher.hash_one(attrs)
    }

    /// The shared set equal to `attrs`, made if none is held, counted as one
    /// more stored route's.
    fn intern(&mut self, attrs: Attrs) -> Arc<Shared> {
        let hash = self.hash(&attrs);
        if let Some(set) = self
            .sets
            .find_mut(hash, |set| set.shared.attrs.same(&attrs))
        {
            set.users += 1;
            return Arc::clone(&set.shared);
        }
        let shared = Arc::new(Shared { attrs, hash });
        self.sets.insert_new(
            hash,
            Set {
                shared: Arc::clone(&shared),
                users: 1,
            },
            |set| set.shared.hash,
        );
        shared
    }

    /// Counts `shared` as used by one route fewer, and frees it if no stored
    /// route uses it now.
    fn release(&mut self, shared: &Arc<Shared>) {
        let is_it = |set: &Set| Arc::ptr_eq(&set.shared, shared);
        let found = self.sets.find_mut(shared.hash, is_it);
        // Every stored route's set was interned and is held until its last
        // user is released.
        debug_assert!(
            found.is_some(),
            "a stored route's attribute set is not held"
        );
        let Some(set) = found else {
            return;
        };
        set.users -= 1;
        if set.users == 0 && !active(Mutant::AttrSetsNeverFreed) {
            self.sets.remove(shared.hash, is_it);
        }
    }
}

/// Whether the route the peer holds for `nlri`, kept in `held`, is the one
/// `attrs` describes, as the peer sees it. If it is, it is no longer kept:
/// the stored route is what the peer holds. `settling` is the table's
/// [`refreshes`](AdjRibOut::refreshes), or `None` while one is unanswered,
/// when nothing settles ([`AdjRibOut::begin_refresh`]).
fn settles<A: IpAddress>(
    held: &mut GrowingMap<Nlri<A>, Aside>,
    nlri: Nlri<A>,
    attrs: &Arc<Shared>,
    settling: Option<u64>,
) -> bool {
    let Some(refreshes) = settling else {
        return false;
    };
    if held.is_empty() {
        return false;
    }
    let settled = held.get(&nlri).is_some_and(|aside| {
        !aside.resend
            && aside.refreshes == refreshes
            && (Arc::ptr_eq(&aside.attrs, attrs)
                || aside
                    .attrs
                    .attrs
                    .route(nlri)
                    .advertises_same(&attrs.attrs.route(nlri)))
    });
    if settled {
        held.remove(&nlri);
    }
    settled
}

/// A stored route: its NLRI, canonical, its shared attribute set, and
/// whether the peer has been sent it (see [what the peer
/// holds](AdjRibOut#what-the-peer-holds)). The flag fits in the padding
/// after the NLRI.
#[derive(Clone)]
struct Stored<A: IpAddress> {
    nlri: Nlri<A>,
    attrs: Arc<Shared>,
    sent: bool,
}

impl<A: IpAddress> Stored<A> {
    fn route(&self) -> Route<A> {
        self.attrs.attrs.route(self.nlri)
    }
}

/// Stored routes keyed by their own NLRI, which [`AdjRibOut::insert`] has
/// made canonical.
///
/// A map from [`CanonicalNlri`] to [`Route`] held every prefix twice, once as
/// the key and once in the route. Here the stored route is the key and a
/// pointer to its attribute set: 16 bytes an entry for IPv4, 32 for IPv6.
///
/// A [`GrowingTable`], so that no insert moves the whole table when it grows
/// (ADR-071).
#[derive(Clone)]
struct RouteTable<A: IpAddress> {
    table: GrowingTable<Stored<A>>,
    /// Non-cryptographic, as the maps of the other RIBs: the keys are not
    /// chosen by an attacker who can see the seed.
    hasher: ahash::RandomState,
}

impl<A: IpAddress> Default for RouteTable<A> {
    fn default() -> Self {
        Self {
            table: GrowingTable::new(),
            hasher: ahash::RandomState::new(),
        }
    }
}

impl<A: IpAddress> RouteTable<A> {
    fn get(&self, key: CanonicalNlri<A>) -> Option<&Stored<A>> {
        let hash = self.hasher.hash_one(key.as_nlri());
        self.table.find(hash, |stored| stored.nlri == key.nlri())
    }

    fn get_mut(&mut self, key: CanonicalNlri<A>) -> Option<&mut Stored<A>> {
        let hash = self.hasher.hash_one(key.as_nlri());
        self.table
            .find_mut(hash, |stored| stored.nlri == key.nlri())
    }

    /// Stores `stored` under its NLRI, which must be canonical and not held
    /// already.
    fn insert_new(&mut self, stored: Stored<A>) {
        debug_assert_eq!(stored.nlri, CanonicalNlri::new(stored.nlri).nlri());
        let Self { table, hasher } = self;
        let hash = hasher.hash_one(stored.nlri);
        table.insert_new(hash, stored, |entry| hasher.hash_one(entry.nlri));
    }

    fn remove(&mut self, key: CanonicalNlri<A>) -> Option<Stored<A>> {
        let hash = self.hasher.hash_one(key.as_nlri());
        self.table.remove(hash, |stored| stored.nlri == key.nlri())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RouteBuilder;
    use ironbgp_types::{AsPath, AsPathSegment, Asn, LocalPref, Origin};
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

    /// Routes whose attribute sets differ (here in MED) do not share a set,
    /// so only the path sharing ("A stored route whose `AS_PATH` equals that
    /// of the route stored before it shares that route's `Arc<AsPath>`") gives
    /// them one path. With equal sets the set alone would.
    #[test]
    fn test_equal_paths_share_one_allocation_across_attribute_sets() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let on = |prefix: &str, med: u32| {
            RouteBuilder::new(
                nlri(prefix),
                Origin::Igp,
                AsPath::from_sequence(vec![Asn::new(64496)]),
            )
            .peer_type(PeerType::External)
            .med(ironbgp_types::Med::new(med))
            .build()
        };
        let first = on("192.0.2.0/24", 10);
        let given = Arc::clone(&first.as_path);
        rib.insert(first);
        rib.insert(on("198.51.100.0/24", 20));

        assert_eq!(rib.attribute_sets(), 2, "precondition: two sets");
        assert!(Arc::ptr_eq(&path_of(&rib, "192.0.2.0/24"), &given));
        assert!(Arc::ptr_eq(&path_of(&rib, "198.51.100.0/24"), &given));
    }

    /// `contains` is "whether a route is stored for `nlri`": not for a prefix
    /// never inserted, nor once it is withdrawn; for any form of a stored
    /// prefix's address (the table keys canonical prefixes).
    #[test]
    fn test_contains_only_what_is_stored() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        assert!(!rib.contains(&nlri("192.0.2.0/24")));
        rib.insert(route_on("192.0.2.0/24", AsPath::new()));
        assert!(rib.contains(&nlri("192.0.2.0/24")));
        assert!(rib.contains(&nlri("192.0.2.7/24")));
        assert!(!rib.contains(&nlri("192.0.2.0/25")));
        assert!(!rib.contains(&nlri("198.51.100.0/24")));
        rib.withdraw(&nlri("192.0.2.0/24"));
        assert!(!rib.contains(&nlri("192.0.2.0/24")));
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

    // ── shared attribute sets (ADR-084) ──────────────────────────────────────

    use crate::mutants::activate;
    use ironbgp_types::{Community, Med, NextHop};

    /// The route every variant below differs from in one field: every field
    /// that can be set is set, and each to a value of its own.
    fn base_route(prefix: &str) -> Route<Ipv4Addr> {
        let mut route = RouteBuilder::new(
            nlri(prefix),
            Origin::Igp,
            AsPath::from_sequence(vec![Asn::new(64496)]),
        )
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .local_pref(LocalPref::new(100))
        .med(Med::new(10))
        .community(Community::from_parts(64496, 666))
        .peer_type(PeerType::External)
        .peer_bgp_id(Ipv4Addr::new(192, 0, 2, 9))
        .build();
        // Not kept, so a route read back has 0.
        route.received_at = 0;
        route
    }

    /// A change to one field of a route.
    type Change = fn(&mut Route<Ipv4Addr>);

    /// One variant of [`base_route`] per field of [`Route`] but the NLRI and
    /// the time of receipt, which is not kept
    /// ([`routes_received_at_different_times_share_a_set`]), each differing
    /// from it in that field alone. The destructuring makes a new field of
    /// `Route` a compile error here until it has a variant.
    fn variants(prefix: &str) -> Vec<(&'static str, Route<Ipv4Addr>)> {
        let Route {
            nlri: _,
            origin: _,
            as_path: _,
            next_hop: _,
            local_pref: _,
            med: _,
            peer_type: _,
            received_at: _,
            peer_bgp_id: _,
            rare: _,
            staleness: _,
        } = base_route(prefix);
        let changes: [(&str, Change); 10] = [
            ("origin", |r| r.origin = Origin::Incomplete),
            ("as_path", |r| {
                r.as_path = Arc::new(AsPath::from_sequence(vec![Asn::new(64497)]));
            }),
            ("next_hop", |r| {
                r.next_hop = Some(NextHop::V4(Ipv4Addr::new(192, 0, 2, 2)));
            }),
            ("local_pref", |r| r.local_pref = Some(LocalPref::new(200))),
            ("med", |r| r.med = Some(Med::new(20))),
            ("peer_type", |r| r.peer_type = PeerType::Internal),
            ("peer_bgp_id", |r| {
                r.peer_bgp_id = Some(Ipv4Addr::new(192, 0, 2, 10));
            }),
            ("rare", |r| {
                r.rare_mut()
                    .communities
                    .push(Community::from_parts(64496, 667));
            }),
            // `None` and the defaults compare unequal as `Route`s, so they
            // are kept apart, and each reads back as stored.
            ("rare, defaults", |r| r.rare = Some(Arc::default())),
            ("staleness", |r| r.staleness = Staleness::GrStale),
        ];
        changes
            .into_iter()
            .map(|(field, change)| {
                let mut route = base_route(prefix);
                change(&mut route);
                assert_ne!(route, base_route(prefix), "{field}: no change");
                (field, route)
            })
            .collect()
    }

    /// Stores, for each variant, the base route and the variant under
    /// prefixes of their own, interleaved, then reads every prefix back.
    /// `Err` names the field whose variant did not read back as stored.
    ///
    /// The oracle is RFC 4271 §3.2: the Adj-RIB-Out "stores information the
    /// local BGP speaker selected for advertisement to its peers", and "the
    /// choice of implementation (for example, 3 copies of the information vs
    /// 1 copy with pointers) is not constrained by the protocol". So each
    /// prefix reads back exactly the route stored for it, whatever is shared.
    fn differing_routes_read_back_as_stored() -> Result<(), String> {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let mut stored = Vec::new();
        for (i, (field, variant)) in variants("10.0.0.0/8").into_iter().enumerate() {
            let a = nlri(&format!("10.{i}.0.0/16"));
            let b = nlri(&format!("10.{i}.1.0/24"));
            let mut base = base_route("10.0.0.0/8");
            base.nlri = a;
            let mut variant = variant;
            variant.nlri = b;
            rib.insert(base.clone());
            rib.insert(variant.clone());
            stored.push((field, base));
            stored.push((field, variant));
        }
        for (field, route) in &stored {
            match rib.get(&route.nlri) {
                Some(got) if got == *route => {}
                got => {
                    return Err(format!(
                        "{field}: {} reads back {got:?}, stored {route:?}",
                        route.nlri
                    ));
                }
            }
        }
        // One set for the base, one for each variant.
        let want = stored.len() / 2 + 1;
        if rib.attribute_sets() != want {
            return Err(format!(
                "{} attribute sets for {want} distinct routes",
                rib.attribute_sets()
            ));
        }
        Ok(())
    }

    /// Routes that differ in any one field keep their own attribute set, and
    /// each prefix reads back exactly what was stored (RFC 4271 §3.2).
    #[test]
    fn routes_with_differing_attributes_stay_distinct() {
        differing_routes_read_back_as_stored().unwrap();
    }

    /// Negative control: a key that ignores one field shares one set between
    /// routes that differ only in it, and the check sees it, by name. Every
    /// field of the key in turn: the destructuring makes a new one a compile
    /// error here.
    #[test]
    fn a_key_that_ignores_one_field_is_caught() {
        let Attrs {
            origin: _,
            as_path: _,
            next_hop: _,
            local_pref: _,
            med: _,
            peer_type: _,
            peer_bgp_id: _,
            rare: _,
            staleness: _,
        } = Attrs::split(base_route("10.0.0.0/8")).1;
        for (field, name) in [
            (AttrField::Origin, "origin"),
            (AttrField::AsPath, "as_path"),
            (AttrField::NextHop, "next_hop"),
            (AttrField::LocalPref, "local_pref"),
            (AttrField::Med, "med"),
            (AttrField::PeerType, "peer_type"),
            (AttrField::PeerBgpId, "peer_bgp_id"),
            (AttrField::Rare, "rare"),
            (AttrField::Staleness, "staleness"),
        ] {
            let _m = activate(Mutant::InternKeyIgnores(field));
            let err = differing_routes_read_back_as_stored().unwrap_err();
            assert!(err.starts_with(&format!("{name}: ")), "{name}: {err}");
        }
    }

    /// Routes whose attributes are equal but separately allocated, as
    /// export builds them one by one, share one set.
    #[test]
    fn equal_attribute_sets_are_stored_once() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        for i in 0..1_000_u32 {
            let mut route = base_route("10.0.0.0/8");
            route.nlri = Nlri::new(Ipv4Addr::from(0x0a00_0000 + (i << 8)), 24).unwrap();
            rib.insert(route);
        }
        assert_eq!(rib.len(), 1_000);
        assert_eq!(rib.attribute_sets(), 1);
    }

    /// When a route was received is no attribute of it, and no part of what is
    /// "carried in the local BGP speaker's UPDATE messages" (RFC 4271 §3.2):
    /// routes alike but for it share one set, and read back alike.
    #[test]
    fn routes_received_at_different_times_share_a_set() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let (a, b) = (nlri("10.0.0.0/16"), nlri("10.1.0.0/16"));
        for (n, received_at) in [(a, 1_000), (b, 1_001)] {
            let mut route = base_route("10.0.0.0/8");
            route.nlri = n;
            route.received_at = received_at;
            rib.insert(route);
        }
        assert_eq!(rib.len(), 2);
        assert_eq!(rib.attribute_sets(), 1);
        for n in [a, b] {
            let mut want = base_route("10.0.0.0/8");
            want.nlri = n;
            want.received_at = 0;
            assert_eq!(rib.get(&n), Some(want), "the time is not kept");
        }
    }

    /// A deterministic generator, so a failure names its seed and step.
    struct XorShift(u64);

    impl XorShift {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// Distinct routes in `routes`, as `Route`'s `==` tells them apart, less
    /// the NLRI: the attribute sets a table holding them needs.
    fn distinct_sets<'a>(routes: impl Iterator<Item = &'a Route<Ipv4Addr>>) -> usize {
        let mut seen: Vec<Route<Ipv4Addr>> = Vec::new();
        for route in routes {
            let mut key = route.clone();
            key.nlri = nlri("0.0.0.0/0");
            if !seen.contains(&key) {
                seen.push(key);
            }
        }
        seen.len()
    }

    /// Inserts, replacements, withdrawals and iBGP split-horizon evictions at
    /// random against a model of what each prefix holds. After every step the
    /// table holds exactly one set for each distinct route its prefixes hold,
    /// and every prefix reads back the model's route; at the end, with every
    /// prefix withdrawn, it holds none. `Err` names the seed and the step.
    fn sets_follow_the_routes(seed: u64) -> Result<(), String> {
        let mut rng = XorShift(seed | 1);
        // An iBGP peer, so that an iBGP-learned route evicts what is stored
        // (RFC 4271 §9.2) and the eviction path is driven too.
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ibgp_peer(), PeerType::Internal);
        let mut model: std::collections::HashMap<Nlri<Ipv4Addr>, Route<Ipv4Addr>> =
            std::collections::HashMap::new();
        let variants = variants("10.0.0.0/8");
        let prefix = |i: u64| {
            Nlri::new(
                Ipv4Addr::from(0x0a00_0000 + (u32::try_from(i).unwrap() << 8)),
                24,
            )
            .unwrap()
        };
        for step in 0..20_000 {
            let at = |what: String| format!("seed {seed} step {step}: {what}");
            let n = prefix(rng.below(64));
            match rng.below(10) {
                0..6 => {
                    // One of a few sets: the base, or a variant.
                    let pick = rng.below(variants.len() as u64 + 1);
                    let mut route = match usize::try_from(pick).unwrap().checked_sub(1) {
                        Some(v) => variants[v].1.clone(),
                        None => base_route("10.0.0.0/8"),
                    };
                    route.nlri = n;
                    // The `peer_type` variant is iBGP-learned, so filtered here.
                    if rib.filters(&route) {
                        model.remove(&n);
                    } else {
                        model.insert(n, route.clone());
                    }
                    rib.insert(route);
                }
                6..9 => {
                    let got = rib.withdraw(&n);
                    if got != model.remove(&n) {
                        return Err(at(format!("withdrawing {n} returned {got:?}")));
                    }
                }
                _ => {
                    // The route stored again, as the MRAI hold-down restores
                    // what was sent.
                    if let Some(route) = rib.get(&n) {
                        rib.insert(route);
                    }
                }
            }
            let want = distinct_sets(model.values());
            if rib.attribute_sets() != want {
                return Err(at(format!(
                    "{} attribute sets, {want} distinct routes stored",
                    rib.attribute_sets()
                )));
            }
            if step % 1_000 == 0 {
                for (n, route) in &model {
                    if rib.get(n).as_ref() != Some(route) {
                        return Err(at(format!("{n} does not read back as stored")));
                    }
                }
            }
        }
        for n in model.keys() {
            rib.withdraw(n);
        }
        if !rib.is_empty() || rib.attribute_sets() != 0 {
            return Err(format!(
                "seed {seed}: {} routes and {} attribute sets left once every prefix was withdrawn",
                rib.len(),
                rib.attribute_sets()
            ));
        }
        Ok(())
    }

    /// An attribute set no stored route uses is freed: the sets held follow
    /// the routes stored, through every way a route leaves the table, and
    /// none is left once every route is withdrawn.
    #[test]
    fn the_attribute_sets_shrink_with_the_routes() {
        for seed in [1, 2, 3] {
            sets_follow_the_routes(seed).unwrap();
        }
    }

    /// Negative control: a table that never frees a set keeps more sets than
    /// its routes use, and the check sees it.
    #[test]
    fn a_set_never_freed_is_caught() {
        let _m = activate(Mutant::AttrSetsNeverFreed);
        let err = sets_follow_the_routes(1).unwrap_err();
        assert!(err.contains("attribute sets"), "{err}");
    }

    /// Each way a route leaves the table frees a set it alone used:
    /// withdrawal, replacement by a route with other attributes, and eviction
    /// by iBGP split horizon (RFC 4271 §9.2).
    #[test]
    fn every_way_out_frees_the_set() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ibgp_peer(), PeerType::Internal);
        let n = nlri("10.0.0.0/8");
        let mut other = base_route("10.0.0.0/8");
        other.med = Some(Med::new(99));

        rib.insert(base_route("10.0.0.0/8"));
        assert_eq!(rib.attribute_sets(), 1);
        rib.withdraw(&n);
        assert_eq!(rib.attribute_sets(), 0, "withdrawal");

        rib.insert(base_route("10.0.0.0/8"));
        rib.insert(other.clone());
        assert_eq!(rib.attribute_sets(), 1, "replacement");
        assert_eq!(rib.get(&n), Some(other));

        let mut internal = base_route("10.0.0.0/8");
        internal.peer_type = PeerType::Internal;
        assert!(matches!(
            rib.insert(internal),
            InsertOutcome::Filtered(Some(_))
        ));
        assert!(rib.is_empty());
        assert_eq!(rib.attribute_sets(), 0, "split-horizon eviction");
    }

    /// A route stored again over itself, as the MRAI hold-down restores what
    /// was sent, returns itself as the route replaced, reads back as stored,
    /// and leaves one set.
    #[test]
    fn storing_a_route_over_itself_keeps_its_set() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let n = nlri("10.0.0.0/8");
        rib.insert(base_route("10.0.0.0/8"));
        let route = rib.get(&n).unwrap();
        match rib.insert(route.clone()) {
            InsertOutcome::Accepted(Some(old)) => assert_eq!(old, route),
            other => panic!("expected a replacement, got {other:?}"),
        }
        assert_eq!(rib.get(&n), Some(route));
        assert_eq!(rib.attribute_sets(), 1);
    }

    /// A cloned table keeps its own counts: emptying the clone frees its sets
    /// and leaves the original's routes and sets as they were.
    #[test]
    fn a_cloned_table_counts_its_own_routes() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        rib.insert(base_route("10.0.0.0/8"));
        rib.insert(base_route("10.1.0.0/16"));
        let mut copy = rib.clone();
        copy.withdraw(&nlri("10.0.0.0/8"));
        copy.withdraw(&nlri("10.1.0.0/16"));
        assert_eq!(copy.attribute_sets(), 0);
        assert_eq!(rib.attribute_sets(), 1);
        let mut want = base_route("10.0.0.0/8");
        want.nlri = nlri("10.0.0.0/8");
        assert_eq!(rib.get(&nlri("10.0.0.0/8")), Some(want));
        rib.withdraw(&nlri("10.0.0.0/8"));
        rib.withdraw(&nlri("10.1.0.0/16"));
        assert_eq!(rib.attribute_sets(), 0);
    }

    /// Fills a table with `n` routes whose attribute sets all differ (each
    /// its own MED), the worst case for the set table, and returns the most
    /// entries one `insert` moved, over both of the table's growing tables
    /// (ADR-071's count, `growing::moved`).
    fn most_moved_by_one_insert(n: usize) -> usize {
        use crate::growing::moved;
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let _ = moved::take_most();
        for i in 0..u32::try_from(n).unwrap() {
            let mut route = base_route("10.0.0.0/8");
            route.nlri = Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap();
            route.med = Some(Med::new(i));
            moved::begin();
            rib.insert(route);
        }
        assert_eq!(rib.attribute_sets(), n);
        moved::take_most()
    }

    /// Distinct sets: 16 segments of them.
    const MANY_SETS: usize = 16 * crate::growing::SEGMENT_ENTRIES;

    /// The set table grows a segment at a time, as the routes' table does
    /// (ADR-071, ADR-084): with as many distinct sets as routes, no insert
    /// moves more than a segment of each, whatever the size of the table.
    #[test]
    fn no_insert_moves_more_than_a_segment_of_sets() {
        let most = most_moved_by_one_insert(MANY_SETS);
        assert!(
            most <= 2 * crate::growing::SEGMENT_ENTRIES,
            "one insert moved {most} entries"
        );
    }

    /// Negative control: the sets in one `hashbrown` table, which moves every
    /// set when it grows, and the check above sees it.
    #[test]
    fn sets_in_one_table_are_caught() {
        let _m = activate(Mutant::AttrSetsInOneTable);
        let most = most_moved_by_one_insert(MANY_SETS);
        assert!(
            most > 2 * crate::growing::SEGMENT_ENTRIES,
            "one insert moved only {most} entries"
        );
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

    // ── what the peer holds ───────────────────────────────────────────────────
    //
    // RFC 4271 §9.2: "A BGP speaker SHOULD NOT advertise a given feasible BGP
    // route from its Adj-RIB-Out if it would produce an UPDATE message
    // containing the same BGP route as was previously advertised." The
    // expected results below come from a model of the peer, kept by the test:
    // what it was last sent, and what the table is to hold.

    /// Route variant `v` for 192.0.2.0/24: 0 and 1 differ only in what is
    /// never encoded (`peer_bgp_id`), so a peer sees them as one route; 2 and
    /// 3 differ from both, and from each other, in `LOCAL_PREF`.
    fn variant(v: u8) -> Route<Ipv4Addr> {
        let mut route = RouteBuilder::new(nlri("192.0.2.0/24"), Origin::Igp, AsPath::new())
            .peer_type(PeerType::External)
            .local_pref(LocalPref::new(if v >= 2 {
                100 + u32::from(v)
            } else {
                100
            }))
            .peer_bgp_id(Ipv4Addr::new(192, 0, 2, 100 + v))
            .build();
        route.received_at = 0;
        route
    }

    fn holds_route(rib: &AdjRibOut<Ipv4Addr>, n: Nlri<Ipv4Addr>) -> Option<Route<Ipv4Addr>> {
        match rib.owed(&n) {
            Owed::Announce(route) => Some(route),
            Owed::Withdraw | Owed::Nothing => None,
        }
    }

    /// A → B (unsent) → A: the table holds A, and the peer is owed nothing.
    #[test]
    fn a_change_back_to_the_route_the_peer_holds_owes_nothing() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let n = nlri("192.0.2.0/24");
        assert!(matches!(
            rib.insert(variant(0)),
            InsertOutcome::Accepted(None)
        ));
        assert!(
            holds_route(&rib, n).is_some(),
            "A is owed before it is sent"
        );
        rib.sent(&n);
        assert!(matches!(rib.owed(&n), Owed::Nothing));
        assert!(matches!(
            rib.insert(variant(2)),
            InsertOutcome::Accepted(Some(_))
        ));
        assert!(matches!(rib.owed(&n), Owed::Announce(_)));
        assert_eq!(rib.held_aside(), 1);
        // Back to A, with another receipt time: the peer sees the same route.
        assert!(matches!(
            rib.insert(variant(1)),
            InsertOutcome::Held(Some(_))
        ));
        assert!(matches!(rib.owed(&n), Owed::Nothing));
        assert_eq!(rib.held_aside(), 0, "nothing is kept once it is undone");
        assert!(rib.get(&n).unwrap().advertises_same(&variant(0)));
    }

    /// A → withdrawn (unsent) → A: nothing owed. And a route announced and
    /// withdrawn before it was sent owes no withdrawal.
    #[test]
    fn a_withdrawal_owes_only_what_the_peer_was_sent() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let n = nlri("192.0.2.0/24");
        rib.insert(variant(0));
        rib.withdraw(&n);
        assert!(matches!(rib.owed(&n), Owed::Nothing), "never sent");
        rib.insert(variant(0));
        rib.sent(&n);
        rib.withdraw(&n);
        assert!(matches!(rib.owed(&n), Owed::Withdraw));
        assert!(matches!(rib.insert(variant(0)), InsertOutcome::Held(None)));
        assert!(matches!(rib.owed(&n), Owed::Nothing));
    }

    /// RFC 2918 §4 (#702): the peer holds a route whose withdrawal is owed
    /// when it asks for the table. The route is back before the withdrawal
    /// goes, while the pass runs or after it: it is sent again both times.
    /// Once that is done, a change back settles as before.
    #[test]
    fn a_route_withdrawn_at_a_refresh_is_sent_when_it_is_back() {
        for back_during_the_pass in [true, false] {
            let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
            let n = nlri("192.0.2.0/24");
            rib.insert(variant(0));
            rib.sent(&n);
            rib.withdraw(&n);
            rib.begin_refresh();
            if !back_during_the_pass {
                rib.end_refresh();
            }
            assert!(matches!(
                rib.insert(variant(0)),
                InsertOutcome::Accepted(None)
            ));
            assert!(matches!(rib.owed(&n), Owed::Announce(_)));
            rib.end_refresh();
            rib.sent(&n);
            assert_eq!(rib.held_aside(), 0);

            rib.withdraw(&n);
            assert!(matches!(rib.insert(variant(0)), InsertOutcome::Held(None)));
            assert!(matches!(rib.owed(&n), Owed::Nothing));
        }
    }

    /// A ROUTE-REFRESH owes the route the peer holds, and a re-insert of the
    /// same route does not cancel that.
    #[test]
    fn a_resend_is_owed_until_sent() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let n = nlri("192.0.2.0/24");
        rib.insert(variant(0));
        rib.sent(&n);
        rib.resend(&n);
        assert!(matches!(rib.owed(&n), Owed::Announce(_)));
        assert!(matches!(
            rib.insert(variant(0)),
            InsertOutcome::Accepted(Some(_))
        ));
        assert!(matches!(rib.owed(&n), Owed::Announce(_)));
        rib.sent(&n);
        assert!(matches!(rib.owed(&n), Owed::Nothing));
        assert_eq!(rib.held_aside(), 0);
    }

    /// A ROUTE-REFRESH while a change is pending: the peer holds A, B is
    /// stored and unsent, the refresh comes, and the route goes back to A
    /// before anything is sent. The refresh still owes A (RFC 2918 §4).
    #[test]
    fn a_refresh_during_a_pending_change_survives_a_change_back() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let n = nlri("192.0.2.0/24");
        rib.insert(variant(0));
        rib.sent(&n);
        rib.insert(variant(2));
        rib.resend(&n);
        assert!(matches!(
            rib.insert(variant(0)),
            InsertOutcome::Accepted(Some(_))
        ));
        assert!(
            matches!(rib.owed(&n), Owed::Announce(_)),
            "the refresh is lost"
        );
        rib.sent(&n);
        assert!(matches!(rib.owed(&n), Owed::Nothing));
        assert_eq!(rib.held_aside(), 0);
    }

    /// A ROUTE-REFRESH while a withdrawal is pending: the peer holds A, A is
    /// withdrawn, the refresh comes, and A is back before anything is sent. The
    /// peer asked for A again after it had A, so it is sent (RFC 2918 §4).
    #[test]
    fn a_refresh_during_a_pending_withdrawal_survives_a_change_back() {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let n = nlri("192.0.2.0/24");
        rib.insert(variant(0));
        rib.sent(&n);
        rib.withdraw(&n);
        rib.resend(&n);
        assert!(matches!(rib.owed(&n), Owed::Withdraw));
        rib.insert(variant(0));
        assert!(
            matches!(rib.owed(&n), Owed::Announce(_)),
            "the refresh is lost"
        );
        rib.sent(&n);
        assert!(matches!(rib.owed(&n), Owed::Nothing));
        assert_eq!(rib.held_aside(), 0);
    }

    #[derive(Debug, Clone, Copy)]
    enum Op {
        Insert(u8),
        Withdraw,
        /// The pump sends what is owed, and the session accepts it.
        Send,
        Resend,
    }

    fn op() -> impl proptest::strategy::Strategy<Value = Op> {
        use proptest::prelude::*;
        prop_oneof![
            4 => (0_u8..4).prop_map(Op::Insert),
            2 => Just(Op::Withdraw),
            3 => Just(Op::Send),
            1 => Just(Op::Resend),
        ]
    }

    /// The peer as the model sees it: the variant it holds, by what it sees.
    fn seen(v: Option<u8>) -> Option<u8> {
        v.map(|v| if v == 1 { 0 } else { v })
    }

    proptest::proptest! {
        /// Any sequence of changes, sends and ROUTE-REFRESHes: the table
        /// always owes the difference between what it holds and what the
        /// peer was sent, and nothing more (RFC 4271 §9.2); and it holds what
        /// was stored last.
        #[test]
        fn the_table_owes_exactly_what_the_peer_lacks(
            ops in proptest::collection::vec(op(), 0..40),
        ) {
            let mut rib: AdjRibOut<Ipv4Addr> =
                AdjRibOut::new(ebgp_peer(), PeerType::External);
            let n = nlri("192.0.2.0/24");
            // Model: what the table is to hold, what the peer holds, and
            // whether a ROUTE-REFRESH owes the route again.
            let mut desired: Option<u8> = None;
            let mut peer: Option<u8> = None;
            let mut refresh = false;
            for op in ops {
                match op {
                    Op::Insert(v) => {
                        let outcome = rib.insert(variant(v));
                        let changed = seen(desired) != seen(Some(v));
                        let held = changed && !refresh && seen(peer) == seen(Some(v));
                        proptest::prop_assert_eq!(
                            matches!(outcome, InsertOutcome::Held(_)),
                            held,
                            "{:?} over {:?}, peer {:?}: {:?}", v, desired, peer, outcome
                        );
                        desired = Some(v);
                    }
                    Op::Withdraw => {
                        rib.withdraw(&n);
                        desired = None;
                    }
                    Op::Send => {
                        match rib.owed(&n) {
                            Owed::Announce(route) => {
                                proptest::prop_assert!(desired.is_some_and(|d| variant(d).advertises_same(&route)));
                                peer = desired;
                            }
                            Owed::Withdraw => peer = None,
                            Owed::Nothing => {}
                        }
                        rib.sent(&n);
                        refresh = false;
                    }
                    Op::Resend => {
                        rib.resend(&n);
                        // The refresh walk visits what is stored, or what the
                        // peer holds and is to lose: whatever changes
                        // meanwhile, the peer is sent the prefix again.
                        if desired.is_some() || peer.is_some() {
                            refresh = true;
                        }
                    }
                }
                let want = match (seen(desired), seen(peer)) {
                    (Some(_), _) if refresh => "announce",
                    (d, p) if d == p => "nothing",
                    (Some(_), _) => "announce",
                    (None, Some(_)) => "withdraw",
                    (None, None) => "nothing",
                };
                let got = match rib.owed(&n) {
                    Owed::Announce(_) => "announce",
                    Owed::Withdraw => "withdraw",
                    Owed::Nothing => "nothing",
                };
                proptest::prop_assert_eq!(got, want, "after {:?}: desired {:?}, peer {:?}", op, desired, peer);
                let owes = match rib.owes(&n) {
                    Owes::Announcement => "announce",
                    Owes::Withdrawal => "withdraw",
                    Owes::Nothing => "nothing",
                };
                proptest::prop_assert_eq!(owes, want, "owes, after {:?}", op);
                proptest::prop_assert_eq!(
                    rib.peer_holds(&n),
                    peer.is_some(),
                    "after {:?}: desired {:?}, peer {:?}", op, desired, peer
                );
                proptest::prop_assert!(rib.held_aside() <= 1);
                if seen(desired) == seen(peer) && !refresh || desired.is_none() && peer.is_none() {
                    proptest::prop_assert_eq!(rib.held_aside(), 0, "kept aside with nothing owed");
                }
            }
        }
    }

    /// The rules of [routes the peer may hold
    /// stale](AdjRibOut#routes-the-peer-may-hold-stale), from RFC 4724 §4.2 (a
    /// stale route stays until replaced by an UPDATE or removed by End-of-RIB)
    /// and RFC 4271 §9 (a withdrawal removes the route; a peer that holds none
    /// is unaffected). Step by step, what is owed.
    fn stale_window_rules() -> Result<(), String> {
        let mut rib: AdjRibOut<Ipv4Addr> = AdjRibOut::new(ebgp_peer(), PeerType::External);
        let check = |what: &str, got: Owes, want: Owes| {
            if got == want {
                Ok(())
            } else {
                Err(format!("{what}: owes {got:?}, expected {want:?}"))
            }
        };
        let p = nlri("192.0.2.0/24");
        let below = [
            nlri("198.51.100.0/24"),
            nlri("203.0.113.0/24"),
            nlri("203.0.113.0/25"),
        ];
        let past = nlri("203.0.113.128/25");
        if rib.owe_stale_withdrawal(&p) != StaleWithdrawal::Closed {
            return Err("owed before the window opened".into());
        }
        check("before the window", rib.owes(&p), Owes::Nothing)?;
        rib.open_stale_window(3);
        if rib.owe_stale_withdrawal(&p) != StaleWithdrawal::Owed {
            return Err("not owed in the window".into());
        }
        check("in the window", rib.owes(&p), Owes::Withdrawal)?;
        if !rib.peer_holds(&p) {
            return Err("the peer is not taken to hold it".into());
        }
        if rib.owe_stale_withdrawal(&p) != StaleWithdrawal::Unneeded {
            return Err("owed twice".into());
        }
        // Announced again: the route is owed, never settled against the stale
        // one, whose attributes the table does not know.
        if !matches!(
            rib.insert(ebgp_route("192.0.2.0/24")),
            InsertOutcome::Accepted(None)
        ) {
            return Err("the route announced again is not accepted as new".into());
        }
        check("announced again", rib.owes(&p), Owes::Announcement)?;
        if !matches!(rib.owed(&p), Owed::Announce(_)) {
            return Err("owed() disagrees with owes()".into());
        }
        if rib.owe_stale_withdrawal(&p) != StaleWithdrawal::Unneeded {
            return Err("a stored route's withdrawal owed".into());
        }
        rib.sent(&p);
        check("sent", rib.owes(&p), Owes::Nothing)?;
        if rib.stale_owed() != 0 {
            return Err(format!("{} still owed once sent", rib.stale_owed()));
        }
        // Withdrawn after it was sent: an ordinary withdrawal.
        rib.withdraw(&p);
        check("withdrawn once sent", rib.owes(&p), Owes::Withdrawal)?;
        if rib.owe_stale_withdrawal(&p) != StaleWithdrawal::Unneeded || rib.stale_owed() != 0 {
            return Err("a withdrawal owed for a route sent is owed again as stale".into());
        }
        // The bound.
        for n in below {
            if rib.owe_stale_withdrawal(&n) != StaleWithdrawal::Owed {
                return Err(format!("{n} not owed below the bound"));
            }
        }
        let full = |first, counted| StaleWithdrawal::Full(StaleDeferred { first, counted });
        if rib.owe_stale_withdrawal(&past) != full(true, true) {
            return Err("owed past the bound, or not the first deferred".into());
        }
        // The same prefix again: deferred, not counted again.
        if rib.owe_stale_withdrawal(&past) != full(false, false) {
            return Err("a prefix deferred twice is counted twice".into());
        }
        if rib.stale_deferred() != 1 {
            return Err(format!("{} deferred, expected 1", rib.stale_deferred()));
        }
        check("past the bound", rib.owes(&past), Owes::Nothing)?;
        // End-of-RIB: no more, and those owed stay owed until sent.
        if rib.close_stale_window() != 1 {
            return Err("closing does not report the one deferred".into());
        }
        rib.sent(&below[0]);
        if rib.owe_stale_withdrawal(&past) != StaleWithdrawal::Closed {
            return Err("owed after the window closed".into());
        }
        check("closed, owed before", rib.owes(&below[1]), Owes::Withdrawal)?;
        // ADR-101 reads `peer_holds`: End-of-RIB swept the stale route.
        if rib.peer_holds(&below[1]) {
            return Err("the peer is taken to hold a route End-of-RIB swept".into());
        }
        check("closed, sent", rib.owes(&below[0]), Owes::Nothing)?;
        Ok(())
    }

    #[test]
    fn a_stale_route_is_owed_its_withdrawal_until_announced_or_sent() {
        stale_window_rules().unwrap();
    }

    /// Negative control: a table that takes the peer to hold a stale route
    /// after End-of-RIB fails the check.
    #[test]
    fn a_stale_route_held_past_the_window_is_caught() {
        let _m = activate(Mutant::StaleHeldPastWindow);
        let err = stale_window_rules().unwrap_err();
        assert!(err.contains("End-of-RIB swept"), "{err}");
    }

    /// Negative control: a table that looks at the stale routes first owes the
    /// withdrawal of a route announced again, and the check sees it.
    #[test]
    fn a_stale_route_shadowing_the_one_announced_is_caught() {
        let _m = activate(Mutant::StaleShadowsRoute);
        let err = stale_window_rules().unwrap_err();
        assert!(err.contains("announced again"), "{err}");
    }

    /// The flag that says whether the peer has been sent a route costs no
    /// memory: a stored route is still 16 bytes for IPv4 and 32 for IPv6.
    #[test]
    fn the_sent_flag_fits_in_padding() {
        assert_eq!(std::mem::size_of::<Stored<Ipv4Addr>>(), 16);
        assert_eq!(std::mem::size_of::<Stored<std::net::Ipv6Addr>>(), 32);
    }
}
