use std::{net::Ipv4Addr, sync::Arc};

use ipnetx::interfaces::IpAddress;
use ironbgp_policy::BgpRoute;
use ironbgp_types::{
    Aggregator, AsPath, Asn, Community, ExtendedCommunity, LargeCommunities, LargeCommunity,
    LocalPref, Med, NextHop, Nlri, Origin, PartialBits, PeerType, UnknownAttribute,
};

/// Whether a route is current or is being retained across a peer restart,
/// and what that means for route selection.
///
/// Staleness is local RIB state: it is never encoded on the wire, and
/// [`prepare_outbound`](crate::outbound::prepare_outbound) resets it to
/// [`Fresh`](Self::Fresh) on the copy that is advertised.
///
/// # Selection semantics
///
/// | Variant | Set by | Effect on best-path selection |
/// |---|---|---|
/// | [`Fresh`](Self::Fresh) | every received or originated route | none |
/// | [`GrStale`](Self::GrStale) | [`AdjRibIn::mark_all_stale`](crate::AdjRibIn::mark_all_stale) | **none** — compared on its attributes like any other route |
///
/// A conventional Graceful Restart stale route keeps its ordinary
/// preference. RFC 4724 §4.2 requires the Receiving Speaker to "retain the
/// routes received from the peer [...] and [...] mark them as stale routing
/// information", and "MUST NOT differentiate between stale and other
/// routing information during forwarding" (restated unchanged by RFC 8538
/// §4.1). RFC 9494 §1 states the consequence for selection directly: "in
/// conventional GR, route preference is not affected."
///
/// # Long-Lived Graceful Restart is not implemented
///
/// RFC 9494 (LLGR) is the mechanism that *does* depreference retained
/// routes: "A least preferred route MUST be treated as less preferred than
/// any other route that is not also least preferred" (§4.4). That rule only
/// applies to a speaker that has advertised the LLGR Capability (§4.3),
/// which ironbgpd never does, so there is no LLGR variant here. Adding
/// LLGR means adding a separate variant (with its own negotiation, timer,
/// and propagation rules) and a least-preferred step in
/// [`best_path`](crate::best_path) — not reusing [`GrStale`](Self::GrStale).
/// The enum is `#[non_exhaustive]` so that variant can be added without a
/// breaking change.
///
/// # Examples
///
/// ```
/// use ironbgp_rib::Staleness;
///
/// assert_eq!(Staleness::default(), Staleness::Fresh);
/// assert!(Staleness::GrStale.is_stale());
/// assert!(!Staleness::Fresh.is_stale());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Staleness {
    /// Current routing information from an established session, or a
    /// locally originated route.
    #[default]
    Fresh,
    /// Retained from a peer whose session ended while Graceful Restart
    /// (RFC 4724 §4.2) was in effect. The route stays a normal candidate for
    /// selection and forwarding until the peer replaces it, the peer's
    /// End-of-RIB sweeps it, or the restart/stale timer deletes it.
    GrStale,
}

impl Staleness {
    /// Returns `true` for any retained (non-[`Fresh`](Self::Fresh)) route.
    #[must_use]
    #[inline]
    pub const fn is_stale(self) -> bool {
        !matches!(self, Self::Fresh)
    }
}

/// The identifier best-path step (f) compares for one route: the BGP
/// Identifier "of the BGP speaker that has advertised the route" (RFC 4271
/// §9.1.2.2 (f)), with `ORIGINATOR_ID` substituted for reflected routes
/// (RFC 4456 §9).
///
/// Build it with [`for_route`](Self::for_route) (or
/// [`RouteAttrs::effective_router_id`]), which is the only place the
/// substitution rule lives, so a comparator cannot compare the reflector's
/// identifier where the originator's is required.
///
/// # Ordering
///
/// `Ord` is preference order — smaller is preferred at step (f):
///
/// - Known identifiers compare as 4-octet unsigned integers in network
///   order, the comparison RFC 4271 §6.8 defines for BGP Identifiers
///   ("converting them to host byte order and treating them as 4-octet
///   unsigned integers"). `1.0.0.0` > `0.255.255.255`.
/// - An unknown identifier sorts **after every known one**. RFC 4271 has no
///   rule for a missing identifier (every session supplies one in its
///   OPEN); it only arises for a route built outside a session. Ranking it
///   last means a route never wins step (f) on missing data, and — unlike
///   skipping step (f) when either side is unknown, which is not transitive
///   for three routes — keeps best-path selection a total order.
///
/// # Examples
///
/// ```
/// use std::net::Ipv4Addr;
/// use ironbgp_rib::EffectiveRouterId;
///
/// let reflector = Some(Ipv4Addr::new(1, 1, 1, 1));
/// let originator = Some(Ipv4Addr::new(9, 9, 9, 9));
///
/// // RFC 4456 §9: a carried `ORIGINATOR_ID` replaces the advertising peer's ID.
/// let reflected = EffectiveRouterId::for_route(reflector, originator);
/// assert_eq!(reflected.get(), originator);
///
/// // Without `ORIGINATOR_ID` the advertising peer's own BGP Identifier is used.
/// let direct = EffectiveRouterId::for_route(Some(Ipv4Addr::new(5, 5, 5, 5)), None);
/// assert!(direct < reflected); // 5.5.5.5 < 9.9.9.9: preferred at step (f)
///
/// // Unknown ranks after every known identifier.
/// let unknown = EffectiveRouterId::for_route(None, None);
/// assert!(!unknown.is_known());
/// assert!(reflected < unknown);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EffectiveRouterId(RouterIdRank);

/// Declaration order is the preference order: the derived `Ord` ranks every
/// `Known` before `Unknown`, and `Known` values by `Ipv4Addr`'s octet-wise
/// (network-order numeric) `Ord`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum RouterIdRank {
    Known(Ipv4Addr),
    Unknown,
}

impl EffectiveRouterId {
    /// The step-(f) identifier of a route advertised by a peer whose BGP
    /// Identifier is `peer_bgp_id` and which carries `originator_id`.
    ///
    /// RFC 4456 §9: "If a route carries the `ORIGINATOR_ID` attribute, then in
    /// Step f) the `ORIGINATOR_ID` SHOULD be treated as the BGP Identifier of
    /// the BGP speaker that has advertised the route." So `originator_id`
    /// wins whenever it is present, even if `peer_bgp_id` is unknown.
    #[must_use]
    #[inline]
    pub const fn for_route(peer_bgp_id: Option<Ipv4Addr>, originator_id: Option<Ipv4Addr>) -> Self {
        match (originator_id, peer_bgp_id) {
            (Some(id), _) | (None, Some(id)) => Self(RouterIdRank::Known(id)),
            (None, None) => Self(RouterIdRank::Unknown),
        }
    }

    /// The identifier, or `None` if neither source supplied one.
    #[must_use]
    #[inline]
    pub const fn get(self) -> Option<Ipv4Addr> {
        match self.0 {
            RouterIdRank::Known(id) => Some(id),
            RouterIdRank::Unknown => None,
        }
    }

    /// Whether an identifier is known.
    #[must_use]
    #[inline]
    pub const fn is_known(self) -> bool {
        matches!(self.0, RouterIdRank::Known(_))
    }
}

/// A concrete BGP route stored in the RIB.
///
/// `Route<A>` is the type that lives in [`AdjRibIn`](crate::AdjRibIn),
/// [`LocRib`](crate::LocRib), and [`AdjRibOut`](crate::AdjRibOut). It holds
/// every standard BGP path attribute alongside the advertised prefix.
///
/// The generic parameter `A` is the address family: `Ipv4Addr` for IPv4
/// routes, `Ipv6Addr` for IPv6 routes.
///
/// `Route<A>` implements [`BgpRoute`] from `ironbgp-policy`, so import
/// and export policies can be applied directly to routes stored in the RIB.
///
/// # Construction
///
/// Use [`RouteBuilder`] for ergonomic construction — only `nlri`, `origin`,
/// and `as_path` are mandatory.
///
/// # Examples
///
/// ```
/// use std::net::Ipv4Addr;
/// use ironbgp_rib::{Route, RouteBuilder};
/// use ironbgp_types::{AsPath, Asn, Nlri, Origin};
///
/// let route = RouteBuilder::new(
///     "10.0.0.0/8".parse::<Nlri<Ipv4Addr>>().unwrap(),
///     Origin::Igp,
///     AsPath::from_sequence(vec![Asn::new(65001)]),
/// )
/// .build();
///
/// assert_eq!(route.origin, Origin::Igp);
/// assert_eq!(route.as_path.path_length(), 1);
/// ```
/// Path attributes that are absent on the vast majority of routes.
///
/// Stored behind `Option<Arc<_>>` on [`Route`] so that routes without any of
/// these attributes pay only 8 bytes (a null pointer) instead of 96+ bytes of
/// inline empty `Vec`s, and routes with the same ones can share them. They
/// are allocated lazily — only when at least one field is non-default.
///
/// `Eq` and `Hash` are derived, so they cover every field: a
/// [`RareAttrsInterner`](crate::RareAttrsInterner) shares one allocation
/// only between values equal in all of them (ADR-025). A field added here
/// must keep both derivable.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct RareAttrs {
    /// Standard BGP communities (RFC 1997).
    pub communities: Vec<Community>,
    /// Large communities (RFC 8092). A set, as §3 requires.
    pub large_communities: LargeCommunities,
    /// Extended communities (RFC 4360).
    pub extended_communities: Vec<ExtendedCommunity>,
    /// Ordered list of cluster IDs this route has passed through
    /// (RFC 4456 `CLUSTER_LIST`, type 10). Empty for non-reflected routes.
    ///
    /// Best-path selection reads only its length, through
    /// [`RouteAttrs::cluster_list_len`] (RFC 4456 §9).
    pub cluster_list: Vec<u32>,
    /// Flag indicating this route is an aggregate with suppressed path info.
    pub atomic_aggregate: bool,
    /// The router that performed aggregation, if known.
    pub aggregator: Option<Aggregator>,
    /// BGP Identifier of the router that first introduced this route into the
    /// iBGP mesh via a route reflector (RFC 4456 `ORIGINATOR_ID`, type 9).
    ///
    /// When present it replaces [`RouteAttrs::peer_bgp_id`] at best-path step
    /// (f) (RFC 4456 §9) — see [`RouteAttrs::effective_router_id`].
    pub originator_id: Option<Ipv4Addr>,
    /// `ONLY_TO_CUSTOMER` (RFC 9234 §3) — route-leak prevention marker. Once
    /// set (either by the peer we received it from, or by us on ingress
    /// per RFC 9234 §5), must be preserved unchanged and must not be
    /// forwarded to a Provider, Peer, or Route Server.
    pub otc: Option<Asn>,
    /// Unrecognized transitive optional attributes, preserved opaquely so
    /// they can be forwarded to other peers per RFC 4271 §5. Only
    /// attributes with both the Optional and Transitive flag bits set are
    /// ever stored here — unrecognized non-transitive attributes are
    /// quietly dropped at ingest, per the same RFC clause.
    pub unknown: Vec<UnknownAttribute>,
    /// Local state, never sent: the caller that originated this route required
    /// its `NEXT_HOP` to be advertised exactly as given. Toward a peer where
    /// that cannot be done, the route is not advertised at all, so a peer is
    /// never sent this route with a next hop the caller did not ask for. It
    /// constrains only this route: a competing route for the same prefix that
    /// is selected instead is exported as usual. See
    /// [`RouteAttrs::next_hop_required`].
    pub next_hop_required: bool,
    /// Which of the attributes above are sent with the Partial bit set. RFC
    /// 4271 §5: once "set to 1 by some previous AS, it MUST NOT be set back to
    /// 0 by the current AS". Names only attributes the route carries, so that
    /// equal routes are equal here too; `unknown` ones need no entry, being
    /// always sent with it (ADR-119). [`BgpRoute`]'s setters keep it: they
    /// drop the bit of an attribute they remove, and set that of one they
    /// attach to a route this speaker did not originate.
    pub partial: PartialBits,
}

// ADR-119: the Partial bits fit in what was padding.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<RareAttrs>() == 152);

impl RareAttrs {
    /// Wraps these attributes for sharing among routes, or `None` when every
    /// field is at its default — the same `None` a [`RouteBuilder`] given
    /// none of them produces, so a route's `rare` is `None` exactly when it
    /// carries no rare attribute however it was built.
    #[must_use]
    pub fn into_shared(self) -> Option<Arc<Self>> {
        (self != Self::default()).then(|| Arc::new(self))
    }

    /// Whether an UPDATE to a `to` peer carries the same for both: see
    /// [`Route::advertises_same`].
    fn sent_alike(&self, other: &Self, to: PeerType) -> bool {
        // Destructured so that a new field must be classified here.
        let Self {
            communities,
            large_communities,
            extended_communities,
            cluster_list,
            atomic_aggregate,
            aggregator,
            originator_id,
            otc,
            unknown,
            next_hop_required: _,
            partial,
        } = self;
        let leaves_as = to == PeerType::External;
        let reflection_sent = !leaves_as && to != PeerType::ConfedMember;
        let extended = |list: &[ExtendedCommunity]| -> Vec<ExtendedCommunity> {
            let kept = list.iter().filter(|c| !leaves_as || c.is_transitive());
            kept.copied().collect()
        };
        *communities == other.communities
            && *large_communities == other.large_communities
            && *atomic_aggregate == other.atomic_aggregate
            && *aggregator == other.aggregator
            && *otc == other.otc
            && *unknown == other.unknown
            && (!reflection_sent
                || (*originator_id == other.originator_id && *cluster_list == other.cluster_list))
            && (*extended_communities == other.extended_communities
                || (leaves_as
                    && extended(extended_communities) == extended(&other.extended_communities)))
            && (*partial == other.partial || {
                // The bit of an attribute left off is not sent.
                let ignored = if extended(extended_communities).is_empty() {
                    PartialBits::EXTENDED_COMMUNITIES
                } else {
                    PartialBits::NONE
                };
                partial.union(ignored) == other.partial.union(ignored)
            })
    }
}

/// A route's attributes: everything in it but its prefix and whether it is
/// stale. What the tables hold once for all the routes that agree on it
/// ([`AttrRecord`](crate::AttrRecord)).
///
/// `Eq` and `Hash` are derived, so they cover every field: two routes share a
/// record only when they are equal in all of them. A field that can differ
/// between routes that should share, as staleness does, belongs in [`Route`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RouteAttrs {
    /// How this route was introduced into BGP.
    pub origin: Origin,
    /// The sequence of ASes this route has traversed.
    ///
    /// Stored as `Arc` so routes from the same UPDATE message can share a
    /// single allocation. Use `Arc::make_mut` for copy-on-write mutation.
    pub as_path: Arc<AsPath>,
    /// The next-hop IP address for forwarding.
    pub next_hop: Option<NextHop>,
    /// Internal preference (iBGP only; stripped on eBGP export).
    pub local_pref: Option<LocalPref>,
    /// External exit discriminator (hint to neighboring ASes).
    pub med: Option<Med>,
    /// Whether this route was learned from an iBGP peer, eBGP peer, or
    /// locally originated.
    ///
    /// Used in best-path selection (RFC 4271 §9.1 steps 3 and 7) and iBGP
    /// split horizon enforcement. Defaults to [`PeerType::External`] when
    /// built with [`RouteBuilder`] without an explicit call to `.peer_type()`.
    pub peer_type: PeerType,
    /// The BGP Identifier (router-id) of the peer this route was learned
    /// from, as advertised in that peer's OPEN message — `None` for locally
    /// originated routes or if the identifier isn't known for some other
    /// reason.
    ///
    /// Distinct from the peer's session/transport IP address (`PeerId`,
    /// tracked separately by the caller): a router's BGP Identifier is
    /// commonly a loopback address unrelated to the physical interface used
    /// for a given peering.
    ///
    /// Best-path step (f) (RFC 4271 §9.1.2.2) does not read this field
    /// directly: it compares [`RouteAttrs::effective_router_id`], which is this
    /// identifier unless the route carries `ORIGINATOR_ID` (RFC 4456 §9).
    /// Set by [`RouteBuilder::peer_bgp_id`]; with neither present the
    /// identifier is unknown and ranks after every known one (see
    /// [`EffectiveRouterId`]).
    pub peer_bgp_id: Option<Ipv4Addr>,
    /// Infrequently-set attributes: communities, cluster list, aggregator, etc.
    ///
    /// `None` when all rare attributes are at their default values, saving
    /// ~96 bytes per route (four empty `Vec`s + padding) on the common path.
    ///
    /// Shared like `as_path`: every route built from one UPDATE, and the
    /// Adj-RIB-In and Loc-RIB copies of a route, point at one allocation.
    /// [`rare_mut`](Self::rare_mut) copies it first if it is shared.
    pub rare: Option<Arc<RareAttrs>>,
}

/// A route to build or edit: its prefix, whether it is stale, and its own copy
/// of its attributes.
///
/// The attributes are read and written as if they were fields of the route
/// (`route.origin`), through [`Deref`](std::ops::Deref) to [`RouteAttrs`].
///
/// Not how a table stores one: see [`SharedRoute`](crate::SharedRoute).
#[derive(Debug, Clone, PartialEq)]
pub struct Route<A: IpAddress> {
    /// The advertised prefix.
    pub nlri: Nlri<A>,
    /// Whether this route is current or retained across a peer restart.
    ///
    /// [`Staleness::GrStale`] is set by
    /// [`AdjRibIn::mark_all_stale`](crate::AdjRibIn::mark_all_stale) when a
    /// Graceful-Restart-capable peer's session ends (RFC 4724 §4.2), and is
    /// replaced when the peer re-announces the route. It does **not** change
    /// the route's preference in best-path selection — see [`Staleness`] for
    /// the RFC basis. Never encoded on the wire.
    pub staleness: Staleness,
    /// The path attributes, and what is known of the peer that sent them.
    pub attrs: RouteAttrs,
}

impl<A: IpAddress> std::ops::Deref for Route<A> {
    type Target = RouteAttrs;

    #[inline]
    fn deref(&self) -> &RouteAttrs {
        &self.attrs
    }
}

impl<A: IpAddress> std::ops::DerefMut for Route<A> {
    #[inline]
    fn deref_mut(&mut self) -> &mut RouteAttrs {
        &mut self.attrs
    }
}

impl RouteAttrs {
    /// Returns the rare attributes, or a static default if absent.
    #[inline]
    #[must_use]
    pub fn rare_or_default(&self) -> &RareAttrs {
        self.rare.as_deref().unwrap_or(&RARE_DEFAULT)
    }

    /// Returns a mutable reference to rare attributes, allocating them if
    /// not yet present and copying them first if another route shares them.
    #[inline]
    pub fn rare_mut(&mut self) -> &mut RareAttrs {
        Arc::make_mut(self.rare.get_or_insert_with(Arc::default))
    }

    /// Whether `self` and `other` carry the same path attributes: equal in
    /// every field an UPDATE's path attributes are made from. Two such routes
    /// encode to the same attributes for any one session, so they can share an
    /// UPDATE (RFC 4271 §9.2). `peer_type` and `peer_bgp_id`, never encoded,
    /// are ignored. A shared `AS_PATH` or rare-attribute
    /// allocation is compared by pointer before by value.
    #[must_use]
    pub fn same_path_attributes(&self, other: &Self) -> bool {
        self.same_but_rare(other)
            && match (&self.rare, &other.rare) {
                (Some(a), Some(b)) if Arc::ptr_eq(a, b) => true,
                _ => self.rare_or_default() == other.rare_or_default(),
            }
    }

    /// [`same_path_attributes`](Self::same_path_attributes), but for `rare`.
    fn same_but_rare(&self, other: &Self) -> bool {
        // Destructured so that a new field must be classified here.
        let Self {
            origin,
            as_path,
            next_hop,
            local_pref,
            med,
            peer_type: _,
            peer_bgp_id: _,
            rare: _,
        } = self;
        *origin == other.origin
            && (Arc::ptr_eq(as_path, &other.as_path) || *as_path == other.as_path)
            && *next_hop == other.next_hop
            && *local_pref == other.local_pref
            && *med == other.med
    }

    /// Notes that this speaker is giving the route the attribute `which`, which
    /// it did not have if `absent`. RFC 4271 §5, of a new optional transitive
    /// attribute: "If they are not attached by the originator, the Partial bit
    /// in the Attribute Flags octet is set to 1." The originator of a
    /// [`Local`](PeerType::Local) route is this speaker. An attribute that was
    /// there is updated, not attached, and keeps its bit (ADR-119).
    fn note_attached(&mut self, which: PartialBits, absent: bool) {
        if absent && self.peer_type != PeerType::Local {
            self.rare_mut().partial.set(which, true);
        }
    }

    /// The `ORIGINATOR_ID` this route carries (RFC 4456 §8), if any.
    #[must_use]
    #[inline]
    pub fn originator_id(&self) -> Option<Ipv4Addr> {
        self.rare.as_deref().and_then(|r| r.originator_id)
    }

    /// Whether the origination of this route required its `NEXT_HOP` to be
    /// advertised exactly as given. Local state: it is never encoded.
    #[must_use]
    #[inline]
    pub fn next_hop_required(&self) -> bool {
        self.rare.as_deref().is_some_and(|r| r.next_hop_required)
    }

    /// The number of cluster IDs in this route's `CLUSTER_LIST`.
    ///
    /// RFC 4456 §9: "The `CLUSTER_LIST` length is zero if a route does not
    /// carry the `CLUSTER_LIST` attribute." Shorter is preferred between
    /// best-path steps (f) and (g).
    #[must_use]
    #[inline]
    pub fn cluster_list_len(&self) -> usize {
        self.rare.as_deref().map_or(0, |r| r.cluster_list.len())
    }

    /// The identifier best-path step (f) compares for this route:
    /// [`originator_id`](Self::originator_id) if carried, else
    /// [`peer_bgp_id`](Self::peer_bgp_id) (RFC 4456 §9).
    ///
    /// # Examples
    ///
    /// ```
    /// use std::net::Ipv4Addr;
    /// use ironbgp_rib::RouteBuilder;
    /// use ironbgp_types::{AsPath, Nlri, Origin};
    ///
    /// let nlri: Nlri<Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
    /// let reflected = RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
    ///     .peer_bgp_id(Ipv4Addr::new(1, 1, 1, 1)) // the route reflector
    ///     .originator_id(Ipv4Addr::new(9, 9, 9, 9)) // the originating client
    ///     .cluster_list(vec![1, 2])
    ///     .build();
    ///
    /// assert_eq!(reflected.effective_router_id().get(), Some(Ipv4Addr::new(9, 9, 9, 9)));
    /// assert_eq!(reflected.cluster_list_len(), 2);
    /// ```
    #[must_use]
    #[inline]
    pub fn effective_router_id(&self) -> EffectiveRouterId {
        EffectiveRouterId::for_route(self.peer_bgp_id, self.originator_id())
    }
}

impl<A: IpAddress> Route<A> {
    /// This route as the tables hand theirs out, for code that reads either.
    #[must_use]
    #[inline]
    pub fn view(&self) -> crate::RouteRef<'_, A> {
        self.into()
    }

    /// Whether a `to` peer would be sent the same thing for `self` and
    /// `other`, two routes export has prepared for it: equal in everything an
    /// UPDATE to it carries. What it is never sent does not count: whether the
    /// route is stale, the kind and BGP Identifier of the peer it came from,
    /// [`next_hop_required`](RouteAttrs::next_hop_required), and what is taken
    /// off only as an UPDATE to such a peer is encoded:
    ///
    /// - toward another AS or Member-AS, `ORIGINATOR_ID` and `CLUSTER_LIST`
    ///   (RFC 4456 §8: "optional, non-transitive");
    /// - toward another AS, non-transitive extended communities (RFC 4360 §6).
    ///
    /// RFC 4271 §9.2: "A BGP speaker SHOULD NOT advertise a given feasible
    /// BGP route from its Adj-RIB-Out if it would produce an UPDATE message
    /// containing the same BGP route as was previously advertised." When in
    /// doubt the answer is `false`: a route sent again is harmless, a change
    /// never sent is not.
    ///
    /// The Partial bits count ([`RareAttrs::partial`]). One change of a bit
    /// does not: a two-octet peer's `AS4_PATH` and `AS4_AGGREGATOR` are sent
    /// partial for a received route and complete for an originated one, so
    /// replacing one by the other, equal in all else, would change that bit
    /// alone. This speaker's peers of that kind are not known here, and to any
    /// other the route would be a repeat (ADR-119).
    #[must_use]
    pub fn advertises_same(&self, other: &Self, to: PeerType) -> bool {
        self.nlri == other.nlri
            && self.same_but_rare(other)
            && match (&self.rare, &other.rare) {
                (Some(a), Some(b)) if Arc::ptr_eq(a, b) => true,
                _ => self
                    .rare_or_default()
                    .sent_alike(other.rare_or_default(), to),
            }
    }
}

static RARE_DEFAULT: RareAttrs = RareAttrs {
    communities: Vec::new(),
    large_communities: LargeCommunities::new(),
    extended_communities: Vec::new(),
    cluster_list: Vec::new(),
    atomic_aggregate: false,
    aggregator: None,
    originator_id: None,
    otc: None,
    unknown: Vec::new(),
    next_hop_required: false,
    partial: PartialBits::NONE,
};

impl<A: IpAddress> BgpRoute for Route<A> {
    type Addr = A;

    fn nlri(&self) -> Nlri<A> {
        self.nlri
    }
    fn origin(&self) -> Origin {
        self.origin
    }
    fn local_pref(&self) -> Option<LocalPref> {
        self.local_pref
    }
    fn med(&self) -> Option<Med> {
        self.med
    }
    fn as_path(&self) -> &AsPath {
        &self.as_path
    }
    fn communities(&self) -> &[Community] {
        &self.rare_or_default().communities
    }
    fn large_communities(&self) -> &[LargeCommunity] {
        &self.rare_or_default().large_communities
    }
    fn extended_communities(&self) -> &[ExtendedCommunity] {
        &self.rare_or_default().extended_communities
    }
    fn next_hop(&self) -> Option<NextHop> {
        self.next_hop
    }
    fn otc(&self) -> Option<Asn> {
        self.rare_or_default().otc
    }

    fn set_origin(&mut self, origin: Origin) {
        self.origin = origin;
    }
    fn set_local_pref(&mut self, lp: Option<LocalPref>) {
        self.local_pref = lp;
    }
    fn set_med(&mut self, med: Option<Med>) {
        self.med = med;
    }
    fn set_as_path(&mut self, path: AsPath) {
        self.as_path = Arc::new(path);
    }
    fn set_communities(&mut self, c: Vec<Community>) {
        if c.is_empty() {
            // Copy shared attributes only if there is something to clear.
            if let Some(r) = &mut self.rare
                && !r.communities.is_empty()
            {
                let r = Arc::make_mut(r);
                r.communities.clear();
                r.partial.set(PartialBits::COMMUNITIES, false);
            }
        } else {
            let absent = self.communities().is_empty();
            self.note_attached(PartialBits::COMMUNITIES, absent);
            self.rare_mut().communities = c;
        }
    }
    fn set_large_communities(&mut self, c: Vec<LargeCommunity>) {
        if c.is_empty() {
            // Copy shared attributes only if there is something to clear.
            if let Some(r) = &mut self.rare
                && !r.large_communities.is_empty()
            {
                let r = Arc::make_mut(r);
                r.large_communities.clear();
                r.partial.set(PartialBits::LARGE_COMMUNITIES, false);
            }
        } else {
            let absent = self.large_communities().is_empty();
            self.note_attached(PartialBits::LARGE_COMMUNITIES, absent);
            self.rare_mut().large_communities = c.into();
        }
    }
    fn set_extended_communities(&mut self, c: Vec<ExtendedCommunity>) {
        if c.is_empty() {
            // Copy shared attributes only if there is something to clear.
            if let Some(r) = &mut self.rare
                && !r.extended_communities.is_empty()
            {
                let r = Arc::make_mut(r);
                r.extended_communities.clear();
                r.partial.set(PartialBits::EXTENDED_COMMUNITIES, false);
            }
        } else {
            let absent = self.extended_communities().is_empty();
            self.note_attached(PartialBits::EXTENDED_COMMUNITIES, absent);
            self.rare_mut().extended_communities = c;
        }
    }
    fn set_next_hop(&mut self, nh: Option<NextHop>) {
        self.next_hop = nh;
    }
    fn set_otc(&mut self, otc: Option<Asn>) {
        if otc.is_none() && self.rare.is_none() {
            return; // no allocation needed to represent "already absent"
        }
        if otc.is_some() {
            let absent = self.otc().is_none();
            self.note_attached(PartialBits::ONLY_TO_CUSTOMER, absent);
        }
        let rare = self.rare_mut();
        rare.otc = otc;
        if otc.is_none() {
            rare.partial.set(PartialBits::ONLY_TO_CUSTOMER, false);
        }
    }
}

fn shared_empty_as_path() -> Arc<AsPath> {
    static EMPTY: std::sync::OnceLock<Arc<AsPath>> = std::sync::OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(AsPath::new())))
}

/// Builder for constructing a [`Route<A>`].
///
/// Only `nlri`, `origin`, and `as_path` are mandatory — all other attributes
/// are optional and default to absent (`None` or empty `Vec`).
///
/// # Examples
///
/// ```
/// use std::net::Ipv4Addr;
/// use ironbgp_rib::{Route, RouteBuilder};
/// use ironbgp_types::{AsPath, Asn, Community, LocalPref, NextHop, Nlri, Origin};
/// use std::net::Ipv4Addr as V4;
///
/// let route = RouteBuilder::new(
///     "192.168.1.0/24".parse::<Nlri<Ipv4Addr>>().unwrap(),
///     Origin::Igp,
///     AsPath::from_sequence(vec![Asn::new(65002), Asn::new(65001)]),
/// )
/// .next_hop(NextHop::V4(V4::new(10, 0, 0, 1)))
/// .local_pref(LocalPref::new(200))
/// .community(Community::from_parts(65000, 100))
/// .build();
///
/// assert_eq!(route.local_pref, Some(LocalPref::new(200)));
/// assert_eq!(route.rare_or_default().communities.len(), 1);
/// ```
pub struct RouteBuilder<A: IpAddress> {
    nlri: Nlri<A>,
    attrs: RouteAttrs,
    /// Added by [`large_community`](Self::large_community), and merged into
    /// `rare` by [`build`](Self::build): repeats are then removed once, not
    /// searched for on every addition.
    large_communities: Vec<LargeCommunity>,
}

impl<A: IpAddress> RouteBuilder<A> {
    /// Creates a builder with the three mandatory BGP attributes.
    ///
    /// `nlri` is the advertised prefix, `origin` describes how the route was
    /// introduced into BGP, and `as_path` is the sequence of ASes it has
    /// traversed.
    #[must_use]
    pub fn new(nlri: Nlri<A>, origin: Origin, as_path: AsPath) -> Self {
        let as_path = if as_path.is_empty() {
            shared_empty_as_path()
        } else {
            Arc::new(as_path)
        };
        Self::with_shared_as_path(nlri, origin, as_path)
    }

    /// Creates a builder sharing an already-allocated `AsPath`.
    ///
    /// Use this in the UPDATE decode loop to share one `Arc<AsPath>` across all
    /// routes in the same UPDATE message instead of allocating per-NLRI.
    #[must_use]
    pub fn with_shared_as_path(nlri: Nlri<A>, origin: Origin, as_path: Arc<AsPath>) -> Self {
        Self {
            nlri,
            attrs: RouteAttrs {
                origin,
                as_path,
                next_hop: None,
                local_pref: None,
                med: None,
                peer_type: PeerType::External,
                peer_bgp_id: None,
                rare: None,
            },
            large_communities: Vec::new(),
        }
    }

    /// Sets the `NEXT_HOP` attribute.
    #[must_use]
    pub fn next_hop(mut self, nh: NextHop) -> Self {
        self.attrs.next_hop = Some(nh);
        self
    }

    /// Sets the `LOCAL_PREF` attribute.
    #[must_use]
    pub fn local_pref(mut self, lp: LocalPref) -> Self {
        self.attrs.local_pref = Some(lp);
        self
    }

    /// Sets the `MED` attribute.
    #[must_use]
    pub fn med(mut self, med: Med) -> Self {
        self.attrs.med = Some(med);
        self
    }

    /// Appends a standard community.
    #[must_use]
    pub fn community(mut self, c: Community) -> Self {
        self.rare_mut().communities.push(c);
        self
    }

    /// Adds a large community. Adding a value the route already has changes
    /// nothing (RFC 8092 §3).
    ///
    /// # Examples
    ///
    /// ```
    /// use ironbgp_policy::BgpRoute;
    /// use ironbgp_rib::RouteBuilder;
    /// use ironbgp_types::{AsPath, LargeCommunity, Nlri, Origin};
    ///
    /// let nlri: Nlri<std::net::Ipv4Addr> = "10.0.0.0/8".parse().unwrap();
    /// let community = LargeCommunity::new(65000, 1, 100);
    /// let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
    ///     .large_community(community)
    ///     .large_community(community)
    ///     .build();
    /// assert_eq!(route.large_communities(), [community]);
    /// ```
    #[must_use]
    pub fn large_community(mut self, lc: LargeCommunity) -> Self {
        self.large_communities.push(lc);
        self
    }

    /// Appends an extended community.
    #[must_use]
    pub fn extended_community(mut self, ec: ExtendedCommunity) -> Self {
        self.rare_mut().extended_communities.push(ec);
        self
    }

    /// Sets the `ATOMIC_AGGREGATE` flag.
    #[must_use]
    pub fn atomic_aggregate(mut self) -> Self {
        self.rare_mut().atomic_aggregate = true;
        self
    }

    /// Sets the `AGGREGATOR` attribute.
    #[must_use]
    pub fn aggregator(mut self, agg: Aggregator) -> Self {
        self.rare_mut().aggregator = Some(agg);
        self
    }

    /// Sets the `ONLY_TO_CUSTOMER` attribute (RFC 9234 §3).
    #[must_use]
    pub fn otc(mut self, asn: Asn) -> Self {
        self.rare_mut().otc = Some(asn);
        self
    }

    /// Sets the `ORIGINATOR_ID` attribute (RFC 4456 §8).
    ///
    /// Replaces the advertising peer's BGP Identifier at best-path step (f)
    /// (RFC 4456 §9) — see [`RouteAttrs::effective_router_id`].
    #[must_use]
    pub fn originator_id(mut self, id: Ipv4Addr) -> Self {
        self.rare_mut().originator_id = Some(id);
        self
    }

    /// Sets the `CLUSTER_LIST` attribute (RFC 4456 §8), most recent cluster
    /// first. An empty list is the same as not carrying the attribute and
    /// does not allocate.
    #[must_use]
    pub fn cluster_list(mut self, list: Vec<u32>) -> Self {
        if list.is_empty() {
            if let Some(rare) = &mut self.attrs.rare {
                Arc::make_mut(rare).cluster_list.clear();
            }
        } else {
            self.rare_mut().cluster_list = list;
        }
        self
    }

    /// Appends an unrecognized transitive optional attribute (RFC 4271 §5).
    #[must_use]
    pub fn unknown_attribute(mut self, attr: UnknownAttribute) -> Self {
        self.rare_mut().unknown.push(attr);
        self
    }

    /// Sets which of the route's attributes have the Partial bit
    /// ([`RareAttrs::partial`]). Name only attributes the route is given.
    #[must_use]
    pub fn partial(mut self, bits: PartialBits) -> Self {
        self.rare_mut().partial = bits;
        self
    }

    /// Requires the route's `NEXT_HOP` to be advertised exactly as set, or the
    /// route not at all ([`RouteAttrs::next_hop_required`]).
    #[must_use]
    pub fn next_hop_required(mut self) -> Self {
        self.rare_mut().next_hop_required = true;
        self
    }

    /// Sets the peer type (iBGP or eBGP) for this route.
    ///
    /// Defaults to [`PeerType::External`] if not called. Set to
    /// [`PeerType::Internal`] for routes received from an iBGP peer.
    /// Sets every rare attribute at once to `rare`, shared rather than
    /// copied: how the routes of one UPDATE come to share one allocation
    /// (see [`RareAttrs::into_shared`]). Replaces any set before.
    #[must_use]
    pub fn shared_rare(mut self, rare: Option<Arc<RareAttrs>>) -> Self {
        self.attrs.rare = rare;
        self.large_communities.clear();
        self
    }

    /// The rare attributes being built, allocated (or unshared) on demand.
    fn rare_mut(&mut self) -> &mut RareAttrs {
        Arc::make_mut(self.attrs.rare.get_or_insert_with(Arc::default))
    }

    #[must_use]
    pub fn peer_type(mut self, pt: PeerType) -> Self {
        self.attrs.peer_type = pt;
        self
    }

    /// Sets the BGP Identifier (router-id) of the peer this route was
    /// learned from, as advertised in that peer's OPEN message.
    ///
    /// Used in best-path step (f) (RFC 4271 §9.1.2.2) — see
    /// [`RouteAttrs::peer_bgp_id`]. Leave unset (`None`) for locally originated
    /// routes.
    #[must_use]
    pub fn peer_bgp_id(mut self, id: Ipv4Addr) -> Self {
        self.attrs.peer_bgp_id = Some(id);
        self
    }

    /// Consumes the builder and returns a [`Route<A>`].
    #[must_use]
    pub fn build(mut self) -> Route<A> {
        if !self.large_communities.is_empty() {
            let added = std::mem::take(&mut self.large_communities);
            let held = &mut self.rare_mut().large_communities;
            if held.is_empty() {
                *held = added.into();
            } else {
                held.extend(added);
            }
        }
        Route {
            nlri: self.nlri,
            staleness: Staleness::Fresh,
            attrs: self.attrs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn nlri(s: &str) -> Nlri<Ipv4Addr> {
        s.parse().unwrap()
    }

    /// The type's doc examples, as unit tests (nextest does not run
    /// doctests): only a retained route is stale (RFC 4724 §4.2), and an
    /// identifier is known when either source gives one (RFC 4456 §9).
    #[test]
    fn staleness_and_router_id_answer_as_documented() {
        assert!(Staleness::GrStale.is_stale());
        assert!(!Staleness::Fresh.is_stale());
        let id = Some(Ipv4Addr::new(192, 0, 2, 1));
        assert!(EffectiveRouterId::for_route(id, None).is_known());
        assert!(EffectiveRouterId::for_route(None, id).is_known());
        assert!(!EffectiveRouterId::for_route(None, None).is_known());
    }

    /// `next_hop_required` is set only by the builder's call.
    #[test]
    fn next_hop_required_only_when_the_builder_requires_it() {
        let plain = || RouteBuilder::new(nlri("192.0.2.0/24"), Origin::Igp, AsPath::new());
        assert!(!plain().build().next_hop_required());
        assert!(plain().next_hop_required().build().next_hop_required());
    }

    /// Routes built with an empty `AS_PATH` (locally originated ones) share
    /// one allocation of it rather than one each.
    #[test]
    fn empty_paths_share_one_allocation() {
        let a = RouteBuilder::new(nlri("192.0.2.0/24"), Origin::Igp, AsPath::new()).build();
        let b = RouteBuilder::new(nlri("198.51.100.0/24"), Origin::Igp, AsPath::new()).build();
        assert!(Arc::ptr_eq(&a.as_path, &b.as_path));
    }

    #[test]
    fn test_route_builder_minimal() {
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new()).build();
        assert_eq!(route.origin, Origin::Igp);
        assert!(route.next_hop.is_none());
        assert!(route.local_pref.is_none());
        assert!(route.med.is_none());
        assert!(route.rare_or_default().communities.is_empty());
        assert!(!route.rare_or_default().atomic_aggregate);
        assert!(route.rare_or_default().aggregator.is_none());
    }

    /// RFC 4271 §9.2: a route is "the same BGP route as was previously
    /// advertised" when the UPDATE would carry the same thing. Bookkeeping
    /// that is never encoded does not count; every attribute does.
    #[test]
    fn advertises_same_ignores_only_what_is_never_encoded() {
        use ironbgp_types::{Asn, Community, LocalPref, Med, NextHop};
        type Change = fn(&mut Route<Ipv4Addr>);
        let route = RouteBuilder::new(
            nlri("10.0.0.0/8"),
            Origin::Igp,
            AsPath::from_sequence(vec![Asn::new(65100)]),
        )
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .local_pref(LocalPref::new(100))
        .peer_bgp_id(Ipv4Addr::new(2, 2, 2, 2))
        .build();

        let mut later = route.clone();
        later.peer_bgp_id = Some(Ipv4Addr::new(3, 3, 3, 3));
        later.staleness = Staleness::GrStale;
        assert_ne!(later, route, "`==` sees the bookkeeping");
        later.peer_type = PeerType::Local;
        assert!(later.advertises_same(&route, PeerType::External));
        // No rare attributes, stored as `None` or as their defaults.
        later.rare = Some(Arc::default());
        later.peer_type = PeerType::Local;
        assert!(later.advertises_same(&route, PeerType::External));

        let changes: [(&str, Change); 7] = [
            ("nlri", |r| r.nlri = "10.0.0.0/9".parse().unwrap()),
            ("origin", |r| r.origin = Origin::Incomplete),
            ("as_path", |r| {
                r.as_path = Arc::new(AsPath::from_sequence(vec![Asn::new(65101)]));
            }),
            ("next_hop", |r| {
                r.next_hop = Some(NextHop::V4(Ipv4Addr::new(192, 0, 2, 2)));
            }),
            ("local_pref", |r| r.local_pref = Some(LocalPref::new(200))),
            ("med", |r| r.med = Some(Med::new(5))),
            ("communities", |r| {
                r.rare_mut()
                    .communities
                    .push(Community::from_parts(65000, 1));
            }),
        ];
        for (field, change) in changes {
            let mut changed = route.clone();
            change(&mut changed);
            assert!(
                !changed.advertises_same(&route, PeerType::External),
                "{field}"
            );
            assert!(
                !route.advertises_same(&changed, PeerType::External),
                "{field}"
            );
        }
    }

    /// Routes that share an UPDATE (RFC 4271 §9.2) differ in NLRI only:
    /// every attribute counts, the NLRI, `peer_type` (not encoded) and the
    /// bookkeeping do not. A copy of a shared allocation compares by value.
    #[test]
    fn same_path_attributes_ignores_the_nlri_and_what_is_never_encoded() {
        use ironbgp_types::{Asn, Community, LocalPref, Med, NextHop};
        type Change = fn(&mut Route<Ipv4Addr>);
        let mut route = RouteBuilder::new(
            nlri("192.0.2.0/24"),
            Origin::Igp,
            AsPath::from_sequence(vec![Asn::new(64496)]),
        )
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .local_pref(LocalPref::new(100))
        .build();
        route
            .rare_mut()
            .communities
            .push(Community::from_parts(64496, 666));

        let mut other = route.clone();
        other.nlri = nlri("198.51.100.0/24");
        other.peer_type = PeerType::Internal;
        other.peer_bgp_id = Some(Ipv4Addr::new(192, 0, 2, 9));
        other.staleness = Staleness::GrStale;
        assert!(other.same_path_attributes(&route));
        assert!(
            !other.advertises_same(&route, PeerType::External),
            "the NLRI differs"
        );
        // Equal, but not shared.
        other.as_path = Arc::new((*route.as_path).clone());
        other.rare = Some(Arc::new(route.rare_or_default().clone()));
        assert!(other.same_path_attributes(&route));
        // No rare attributes, stored as `None` or as their defaults.
        let (mut bare, mut defaults) = (route.clone(), route.clone());
        bare.rare = None;
        defaults.rare = Some(Arc::default());
        assert!(bare.same_path_attributes(&defaults));
        assert!(defaults.same_path_attributes(&bare));

        let changes: [(&str, Change); 6] = [
            ("origin", |r| r.origin = Origin::Incomplete),
            ("as_path", |r| {
                r.as_path = Arc::new(AsPath::from_sequence(vec![Asn::new(64497)]));
            }),
            ("next_hop", |r| {
                r.next_hop = Some(NextHop::V4(Ipv4Addr::new(192, 0, 2, 2)));
            }),
            ("local_pref", |r| r.local_pref = Some(LocalPref::new(200))),
            ("med", |r| r.med = Some(Med::new(5))),
            ("communities", |r| {
                r.rare_mut()
                    .communities
                    .push(Community::from_parts(64496, 1));
            }),
        ];
        for (field, change) in changes {
            let mut changed = route.clone();
            change(&mut changed);
            assert!(!changed.same_path_attributes(&route), "{field}");
            assert!(!route.same_path_attributes(&changed), "{field}");
        }
    }

    #[test]
    fn test_route_builder_full() {
        use ironbgp_types::{Aggregator, Asn, Community, LocalPref, Med, NextHop};
        let route = RouteBuilder::new(
            nlri("192.168.1.0/24"),
            Origin::Igp,
            AsPath::from_sequence(vec![Asn::new(65002), Asn::new(65001)]),
        )
        .next_hop(NextHop::V4(Ipv4Addr::new(10, 0, 0, 1)))
        .local_pref(LocalPref::new(200))
        .med(Med::new(50))
        .community(Community::from_parts(65000, 100))
        .atomic_aggregate()
        .aggregator(Aggregator::new(Asn::new(65001), Ipv4Addr::new(1, 1, 1, 1)))
        .build();

        assert_eq!(route.local_pref, Some(LocalPref::new(200)));
        assert_eq!(route.med, Some(Med::new(50)));
        assert_eq!(route.rare_or_default().communities.len(), 1);
        assert!(route.rare_or_default().atomic_aggregate);
        assert!(route.rare_or_default().aggregator.is_some());
    }

    #[test]
    fn test_route_bgproute_getters() {
        use ironbgp_policy::BgpRoute;
        use ironbgp_types::{Asn, LocalPref};

        let route = RouteBuilder::new(
            nlri("10.0.0.0/8"),
            Origin::Igp,
            AsPath::from_sequence(vec![Asn::new(65001)]),
        )
        .local_pref(LocalPref::new(150))
        .build();

        assert_eq!(route.origin(), Origin::Igp);
        assert_eq!(route.local_pref(), Some(LocalPref::new(150)));
        assert_eq!(route.as_path().path_length(), 1);
        assert_eq!(route.nlri(), nlri("10.0.0.0/8"));
    }

    #[test]
    fn test_route_bgproute_setters() {
        use ironbgp_policy::BgpRoute;
        use ironbgp_types::{Asn, LocalPref};

        let mut route =
            RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Incomplete, AsPath::new()).build();

        route.set_origin(Origin::Igp);
        assert_eq!(route.origin(), Origin::Igp);

        route.set_local_pref(Some(LocalPref::new(200)));
        assert_eq!(route.local_pref(), Some(LocalPref::new(200)));

        route.set_local_pref(None);
        assert_eq!(route.local_pref(), None);

        route.set_as_path(AsPath::from_sequence(vec![Asn::new(65001)]));
        assert_eq!(route.as_path().path_length(), 1);
    }

    #[test]
    fn test_route_builder_otc_defaults_to_none_and_lazily_allocates() {
        use ironbgp_types::Asn;

        let bare = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new()).build();
        assert!(
            bare.rare.is_none(),
            "no rare attrs set — box stays unallocated"
        );
        assert_eq!(bare.rare_or_default().otc, None);

        let with_otc = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .otc(Asn::new(65001))
            .build();
        assert_eq!(with_otc.rare_or_default().otc, Some(Asn::new(65001)));
    }

    #[test]
    fn test_route_bgproute_otc_getter_and_setter() {
        use ironbgp_policy::BgpRoute;
        use ironbgp_types::Asn;

        let mut route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new()).build();
        assert_eq!(route.otc(), None);

        route.set_otc(Some(Asn::new(65099)));
        assert_eq!(route.otc(), Some(Asn::new(65099)));

        route.set_otc(None);
        assert_eq!(route.otc(), None);
    }

    #[test]
    fn test_route_set_otc_none_on_unallocated_rare_does_not_allocate() {
        use ironbgp_policy::BgpRoute;

        let mut route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new()).build();
        assert!(route.rare.is_none());
        route.set_otc(None);
        assert!(
            route.rare.is_none(),
            "setting OTC to None on a route with no rare attrs must not allocate"
        );
    }

    /// RFC 8092 §3: however a route is built or rewritten, it holds each large
    /// community once.
    #[test]
    fn large_communities_are_a_set_however_they_are_written() {
        use ironbgp_types::LargeCommunity;
        let [a, b, c] = [1, 2, 3].map(|n| LargeCommunity::new(65000, 1, n));
        let builder = || RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new());

        let mut route = builder()
            .large_community(a)
            .large_community(b)
            .large_community(a)
            .build();
        assert_eq!(route.large_communities(), [a, b]);

        route.set_large_communities(vec![c, c, a]);
        assert_eq!(route.large_communities(), [c, a]);

        let shared = RareAttrs {
            large_communities: vec![a, b].into(),
            ..RareAttrs::default()
        }
        .into_shared();
        // Added after the shared attributes: merged with them.
        let merged = builder()
            .shared_rare(shared.clone())
            .large_community(b)
            .large_community(c)
            .build();
        assert_eq!(merged.large_communities(), [a, b, c]);
        assert_eq!(shared.as_ref().unwrap().large_communities[..], [a, b]);
        // Added before: replaced, as `shared_rare` documents.
        let replaced = builder().large_community(c).shared_rare(shared).build();
        assert_eq!(replaced.large_communities(), [a, b]);
    }

    /// Adding a community a route already has writes nothing, so attributes
    /// that routes share stay shared (ADR-025).
    #[test]
    fn adding_a_held_large_community_keeps_attributes_shared() {
        use ironbgp_policy::{Action, AddLargeCommunity};
        use ironbgp_types::LargeCommunity;
        let held = LargeCommunity::new(65000, 1, 1);
        let shared = RareAttrs {
            large_communities: vec![held].into(),
            ..RareAttrs::default()
        }
        .into_shared();
        let mut route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .shared_rare(shared.clone())
            .build();
        AddLargeCommunity::new(held).apply(&mut route);
        assert!(Arc::ptr_eq(
            route.rare.as_ref().unwrap(),
            shared.as_ref().unwrap()
        ));
    }

    /// RFC 4271 §5 on what a policy does to an optional transitive attribute:
    /// attached to a route from elsewhere it is partial ("If they are not
    /// attached by the originator, the Partial bit ... is set to 1"), to one
    /// originated here it is not; updated ("MAY be updated"), it keeps the bit
    /// it has, since one set "MUST NOT be set back to 0"; removed, it leaves
    /// none.
    #[test]
    fn a_policy_attaches_updates_and_removes_the_partial_bit_with_the_attribute() {
        use ironbgp_policy::BgpRoute;
        use ironbgp_types::{Asn, ExtendedCommunity, LargeCommunity};
        /// Gives the attribute its `n`th value, or removes it.
        type Set = fn(&mut Route<Ipv4Addr>, Option<u16>);
        let attributes: [(PartialBits, Set); 4] = [
            (PartialBits::COMMUNITIES, |r, n| {
                r.set_communities(
                    n.map(|n| Community::from_parts(65000, n))
                        .into_iter()
                        .collect(),
                );
            }),
            (PartialBits::LARGE_COMMUNITIES, |r, n| {
                let value = n.map(|n| LargeCommunity::new(65000, 1, n.into()));
                r.set_large_communities(value.into_iter().collect());
            }),
            (PartialBits::EXTENDED_COMMUNITIES, |r, n| {
                let value = n.map(|n| ExtendedCommunity::route_target_as2(65000, n.into()));
                r.set_extended_communities(value.into_iter().collect());
            }),
            (PartialBits::ONLY_TO_CUSTOMER, |r, n| {
                r.set_otc(n.map(|n| Asn::new(n.into())));
            }),
        ];
        for (which, set) in attributes {
            for from in [
                PeerType::External,
                PeerType::Internal,
                PeerType::ConfedMember,
                PeerType::Local,
            ] {
                let attached = if from == PeerType::Local {
                    PartialBits::NONE
                } else {
                    which
                };
                let mut route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
                    .peer_type(from)
                    .build();
                set(&mut route, Some(1));
                assert_eq!(
                    route.rare_or_default().partial,
                    attached,
                    "{which:?} {from:?}"
                );

                // As received, with the bit and without it.
                for received in [which, PartialBits::NONE] {
                    route.rare_mut().partial = received;
                    set(&mut route, Some(2));
                    assert_eq!(route.rare_or_default().partial, received, "updated");
                    set(&mut route, None);
                    assert_eq!(*route.rare_or_default(), RareAttrs::default(), "removed");
                    set(&mut route, Some(3));
                    assert_eq!(route.rare_or_default().partial, attached, "attached anew");
                }
            }
        }
    }

    #[test]
    fn test_route_builder_large_and_extended_community() {
        use ironbgp_types::{ExtendedCommunity, LargeCommunity};

        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .large_community(LargeCommunity::new(65000, 1, 100))
            .large_community(LargeCommunity::new(65001, 2, 200))
            .extended_community(ExtendedCommunity::route_target_as2(65000, 1))
            .build();

        assert_eq!(route.rare_or_default().large_communities.len(), 2);
        assert_eq!(route.rare_or_default().extended_communities.len(), 1);
    }

    #[test]
    fn test_route_bgproute_remaining_getters() {
        use ironbgp_policy::BgpRoute;
        use ironbgp_types::{ExtendedCommunity, LargeCommunity, Med, NextHop};

        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .med(Med::new(50))
            .next_hop(NextHop::V4(Ipv4Addr::new(10, 0, 0, 1)))
            .community(ironbgp_types::Community::from_parts(65000, 100))
            .large_community(LargeCommunity::new(65000, 1, 2))
            .extended_community(ExtendedCommunity::route_target_as2(65000, 1))
            .build();

        assert_eq!(route.med(), Some(Med::new(50)));
        assert_eq!(
            route.next_hop(),
            Some(NextHop::V4(Ipv4Addr::new(10, 0, 0, 1)))
        );
        assert_eq!(route.communities().len(), 1);
        assert_eq!(route.large_communities().len(), 1);
        assert_eq!(route.extended_communities().len(), 1);
    }

    #[test]
    fn test_route_bgproute_remaining_setters() {
        use ironbgp_policy::BgpRoute;
        use ironbgp_types::{Community, ExtendedCommunity, LargeCommunity, Med, NextHop};

        let mut route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new()).build();

        route.set_med(Some(Med::new(100)));
        assert_eq!(route.med(), Some(Med::new(100)));

        route.set_med(None);
        assert_eq!(route.med(), None);

        route.set_next_hop(Some(NextHop::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert_eq!(
            route.next_hop(),
            Some(NextHop::V4(Ipv4Addr::new(192, 168, 1, 1)))
        );

        route.set_next_hop(None);
        assert_eq!(route.next_hop(), None);

        route.set_communities(vec![Community::from_parts(65000, 1)]);
        assert_eq!(route.communities().len(), 1);

        route.set_large_communities(vec![LargeCommunity::new(65000, 1, 2)]);
        assert_eq!(route.large_communities().len(), 1);

        route.set_extended_communities(vec![ExtendedCommunity::route_target_as2(65000, 1)]);
        assert_eq!(route.extended_communities().len(), 1);
    }

    // ── EffectiveRouterId (RFC 4271 §9.1.2.2 (f), RFC 4456 §9) ─────────────

    #[test]
    fn effective_router_id_substitutes_originator_id_when_carried() {
        // RFC 4456 §9: "If a route carries the ORIGINATOR_ID attribute, then
        // in Step f) the ORIGINATOR_ID SHOULD be treated as the BGP
        // Identifier of the BGP speaker that has advertised the route."
        let peer = Ipv4Addr::new(1, 1, 1, 1);
        let orig = Ipv4Addr::new(9, 9, 9, 9);
        assert_eq!(
            EffectiveRouterId::for_route(Some(peer), Some(orig)).get(),
            Some(orig)
        );
        assert_eq!(
            EffectiveRouterId::for_route(None, Some(orig)).get(),
            Some(orig)
        );
        assert_eq!(
            EffectiveRouterId::for_route(Some(peer), None).get(),
            Some(peer)
        );
        assert_eq!(EffectiveRouterId::for_route(None, None).get(), None);
        assert!(!EffectiveRouterId::for_route(None, None).is_known());
    }

    #[test]
    fn effective_router_id_orders_as_unsigned_32_bit_integers() {
        // RFC 4271 §6.8: BGP Identifiers are compared by "converting them to
        // host byte order and treating them as 4-octet unsigned integers".
        let ids = [
            Ipv4Addr::new(0, 0, 0, 1),
            Ipv4Addr::new(0, 255, 255, 255),
            Ipv4Addr::new(1, 0, 0, 0),
            Ipv4Addr::new(127, 255, 255, 255),
            Ipv4Addr::new(128, 0, 0, 0),
            Ipv4Addr::BROADCAST,
        ];
        for a in ids {
            for b in ids {
                assert_eq!(
                    EffectiveRouterId::for_route(Some(a), None)
                        .cmp(&EffectiveRouterId::for_route(Some(b), None)),
                    u32::from(a).cmp(&u32::from(b)),
                    "{a} vs {b}"
                );
            }
        }
    }

    #[test]
    fn effective_router_id_ranks_unknown_after_every_known_identifier() {
        let unknown = EffectiveRouterId::for_route(None, None);
        for known in [Ipv4Addr::new(0, 0, 0, 1), Ipv4Addr::BROADCAST] {
            assert!(EffectiveRouterId::for_route(Some(known), None) < unknown);
            assert!(EffectiveRouterId::for_route(None, Some(known)) < unknown);
        }
        assert_eq!(unknown, EffectiveRouterId::for_route(None, None));
    }

    #[test]
    fn route_reflection_accessors_read_rare_attrs() {
        let bare = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .peer_bgp_id(Ipv4Addr::new(2, 2, 2, 2))
            .build();
        assert_eq!(bare.originator_id(), None);
        // RFC 4456 §9: "The CLUSTER_LIST length is zero if a route does not
        // carry the CLUSTER_LIST attribute."
        assert_eq!(bare.cluster_list_len(), 0);
        assert_eq!(
            bare.effective_router_id().get(),
            Some(Ipv4Addr::new(2, 2, 2, 2))
        );

        let reflected = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .peer_bgp_id(Ipv4Addr::new(2, 2, 2, 2))
            .originator_id(Ipv4Addr::new(7, 7, 7, 7))
            .cluster_list(vec![10, 20, 30])
            .build();
        assert_eq!(reflected.originator_id(), Some(Ipv4Addr::new(7, 7, 7, 7)));
        assert_eq!(reflected.rare_or_default().cluster_list, vec![10, 20, 30]);
        assert_eq!(reflected.cluster_list_len(), 3);
        assert_eq!(
            reflected.effective_router_id().get(),
            Some(Ipv4Addr::new(7, 7, 7, 7))
        );
    }

    #[test]
    fn route_builder_empty_cluster_list_does_not_allocate() {
        let route = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .cluster_list(Vec::new())
            .build();
        assert!(route.rare.is_none());
        assert_eq!(route.cluster_list_len(), 0);
    }

    #[test]
    fn test_route_clone() {
        let original = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new()).build();
        let cloned = original.clone();
        assert_eq!(original, cloned);
    }

    // ── Shared rare attributes (copy-on-write) ──────────────────────────────

    fn with_communities(prefix: &str, rare: Option<Arc<RareAttrs>>) -> Route<Ipv4Addr> {
        RouteBuilder::new(nlri(prefix), Origin::Igp, AsPath::new())
            .shared_rare(rare)
            .build()
    }

    fn community(n: u32) -> Community {
        Community::new(n)
    }

    #[test]
    fn into_shared_is_none_exactly_when_nothing_is_set() {
        assert!(RareAttrs::default().into_shared().is_none());
        let set = RareAttrs {
            atomic_aggregate: true,
            ..RareAttrs::default()
        };
        assert!(set.into_shared().is_some());
    }

    /// A route built from a shared block equals one built attribute by
    /// attribute, so sharing changes no comparison (e.g. the Adj-RIB-Out's
    /// "already advertised" check).
    #[test]
    fn shared_rare_equals_built_rare() {
        let shared = RareAttrs {
            communities: vec![community(1), community(2)],
            cluster_list: vec![7],
            ..RareAttrs::default()
        }
        .into_shared();
        let built = RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new())
            .community(community(1))
            .community(community(2))
            .cluster_list(vec![7])
            .build();
        assert_eq!(with_communities("10.0.0.0/8", shared), built);
        assert_eq!(
            with_communities("10.0.0.0/8", RareAttrs::default().into_shared()),
            RouteBuilder::new(nlri("10.0.0.0/8"), Origin::Igp, AsPath::new()).build(),
        );
    }

    /// Routes sharing rare attributes are independent: changing one, as
    /// import or export policy does, leaves the others as they were.
    #[test]
    fn changing_shared_rare_attributes_copies_them() {
        let shared = RareAttrs {
            communities: vec![community(1)],
            ..RareAttrs::default()
        }
        .into_shared();
        let mut a = with_communities("10.0.0.0/8", shared.clone());
        let b = with_communities("11.0.0.0/8", shared);
        assert!(Arc::ptr_eq(
            a.rare.as_ref().unwrap(),
            b.rare.as_ref().unwrap()
        ));

        a.set_communities(vec![community(9)]);
        assert_eq!(a.rare_or_default().communities, vec![community(9)]);
        assert_eq!(
            b.rare_or_default().communities,
            vec![community(1)],
            "b unchanged"
        );

        let mut c = b.clone();
        c.rare_mut().originator_id = Some(Ipv4Addr::new(192, 0, 2, 1));
        assert_eq!(
            b.originator_id(),
            None,
            "b unchanged by rare_mut on a clone"
        );

        let mut d = b.clone();
        d.set_communities(Vec::new());
        assert!(d.rare_or_default().communities.is_empty());
        assert_eq!(
            b.rare_or_default().communities,
            vec![community(1)],
            "b unchanged by a clear"
        );
    }

    /// Clearing an attribute that is already empty does not copy the block.
    #[test]
    fn clearing_an_empty_attribute_keeps_the_block_shared() {
        let shared = RareAttrs {
            otc: Some(Asn::new(64500)),
            ..RareAttrs::default()
        }
        .into_shared();
        let mut a = with_communities("10.0.0.0/8", shared.clone());
        a.set_communities(Vec::new());
        assert!(Arc::ptr_eq(
            a.rare.as_ref().unwrap(),
            shared.as_ref().unwrap()
        ));
        a.set_large_communities(Vec::new());
        assert!(
            Arc::ptr_eq(a.rare.as_ref().unwrap(), shared.as_ref().unwrap()),
            "large communities"
        );
        a.set_extended_communities(Vec::new());
        assert!(
            Arc::ptr_eq(a.rare.as_ref().unwrap(), shared.as_ref().unwrap()),
            "extended communities"
        );
    }
}
