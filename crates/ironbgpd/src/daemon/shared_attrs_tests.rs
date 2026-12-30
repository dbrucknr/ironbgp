// daemon/shared_attrs_tests.rs — the tables hold a prefix and a shared,
// read-only attribute record, not a route object each (ADR-113 step 2), and
// that changes nothing the daemon selects, stores or sends (gate 1).
//
// The oracle is the storage as it was before, kept here as a model
// (`before`): one `Arc` of a whole route per table entry, copied before it is
// changed. A small speaker over it (`Model`) is fed the same random UPDATEs,
// session losses with and without Graceful Restart, End-of-RIBs,
// originations and import-policy changes as a real `DaemonState`. After every
// step the daemon must hold what the model holds, in every Adj-RIB-In and as
// Loc-RIB candidates and best routes, field by field, and must have sent each
// peer exactly the changes the model's best routes call for.
//
// What the model takes from production code is what this storage change does
// not touch: the decision process and the export transforms, both through the
// public `Route` type. Import policy is written out again here.

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use ironbgp_policy::action::{ActionSequence, AddCommunity, SetLocalPref, SetMed};
use ironbgp_policy::condition::AnyCondition;
use ironbgp_policy::term::PolicyBuilder;
use ironbgp_policy::{Accept, BgpRoute, Condition, DefaultAction, Policy, Reject};
use ironbgp_rib::{AdjRibIn, LocRib, PeerId, RareAttrs, Route, RouteBuilder, RouteRef, Staleness};
use ironbgp_session::message::{
    Capability, GracefulRestartFamily, MpReachNlri, MpUnreachNlri, PathAttribute, Prefix,
    UpdateMessage,
};
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{
    AfiSafi, AsPath, AsPathSegment, Asn, Community, IpAddress, LargeCommunity, LocalPref, Med,
    NextHop, Nlri, Origin, PartialBits, PeerType,
};
use proptest::prelude::*;
use proptest::strategy::ValueTree as _;

use super::last_feasible_tests::{FixedOracle, Receivers};
use super::{DaemonState, LOCAL_ORIGIN_PEER};
use crate::outbound::{
    Export, export_route_v4, export_route_v6, route_to_attributes, route_v6_to_attributes,
};

const LOCAL_AS: u32 = 64512;

/// A peer: its address and BGP Identifier, its AS, and whether it negotiates
/// Graceful Restart. The last is internal, so its LOCAL_PREF counts and iBGP
/// split horizon applies.
const PEERS: [(Ipv4Addr, u32, bool); 4] = [
    (Ipv4Addr::new(192, 0, 2, 2), 64601, true),
    (Ipv4Addr::new(192, 0, 2, 3), 64602, true),
    (Ipv4Addr::new(192, 0, 2, 4), 64603, false),
    (Ipv4Addr::new(192, 0, 2, 5), LOCAL_AS, true),
];

const V4_PREFIXES: u8 = 8;
const V6_PREFIXES: u8 = 4;

/// What a rewriting import policy adds.
const IMPORT_TAG: Community = Community::from_parts(64512, 77);

fn ip(peer: usize) -> IpAddr {
    IpAddr::V4(PEERS[peer].0)
}

fn peer_type(peer: usize) -> PeerType {
    if PEERS[peer].1 == LOCAL_AS {
        PeerType::Internal
    } else {
        PeerType::External
    }
}

fn v4_prefix(i: u8) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::new(198, 51, 100, i * 32), 27).unwrap()
}

fn v6_prefix(i: u8) -> Nlri<Ipv6Addr> {
    let net = Ipv6Addr::new(0x2001, 0xdb8, u16::from(i), 0, 0, 0, 0, 0);
    Nlri::new(net, 48).unwrap()
}

/// Which of the prefixes above `nlri` is, in either family.
fn index_of<A: IpAddress>(nlri: Nlri<A>) -> u128 {
    let bits = nlri.prefix().ip().to_u128();
    if A::BITS == 32 {
        (bits >> 5) & 7
    } else {
        (bits >> 80) & 0xffff
    }
}

/// The next hops an UPDATE can carry; the last does not resolve
/// (`FixedOracle`).
fn v4_next_hop(i: u8) -> Ipv4Addr {
    match i {
        3 => Ipv4Addr::new(198, 51, 100, 99),
        i => Ipv4Addr::new(203, 0, 113, 1 + i),
    }
}

fn v6_next_hop(i: u8) -> Ipv6Addr {
    match i {
        3 => Ipv6Addr::new(0x2001, 0xdb8, 0xffff, 0, 0, 0, 0, 0x99),
        i => Ipv6Addr::new(0x2001, 0xdb8, 0xee, 0, 0, 0, 0, 1 + u16::from(i)),
    }
}

/// The storage as it was before ADR-113 step 2: one shared, copy-on-write
/// route object per table entry.
mod before {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    pub(super) struct OldRoute<A: IpAddress> {
        pub(super) nlri: Nlri<A>,
        pub(super) origin: Origin,
        pub(super) as_path: Arc<AsPath>,
        pub(super) next_hop: Option<NextHop>,
        pub(super) local_pref: Option<LocalPref>,
        pub(super) med: Option<Med>,
        pub(super) peer_type: PeerType,
        pub(super) peer_bgp_id: Option<Ipv4Addr>,
        pub(super) rare: Option<Arc<RareAttrs>>,
        pub(super) staleness: Staleness,
    }

    impl<A: IpAddress> OldRoute<A> {
        /// The route through the public builder, for the production code the
        /// model calls: selection and export.
        pub(super) fn to_route(&self) -> Route<A> {
            let mut b = RouteBuilder::with_shared_as_path(
                self.nlri,
                self.origin,
                Arc::clone(&self.as_path),
            )
            .peer_type(self.peer_type)
            .shared_rare(self.rare.clone());
            if let Some(nh) = self.next_hop {
                b = b.next_hop(nh);
            }
            if let Some(lp) = self.local_pref {
                b = b.local_pref(lp);
            }
            if let Some(med) = self.med {
                b = b.med(med);
            }
            if let Some(id) = self.peer_bgp_id {
                b = b.peer_bgp_id(id);
            }
            let mut route = b.build();
            route.staleness = self.staleness;
            route
        }
    }

    /// A defect planted in the old storage, for the negative controls: the
    /// comparison must see each. They are the ways a shared record could go
    /// wrong, made here so that they stay independent of how the daemon
    /// stores a route.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Planted {
        /// Every route of an UPDATE is stored with the first one's next hop.
        OneNextHopPerUpdate,
        /// Import policy edits the route both tables share.
        PolicyEditsShared,
        /// A Loc-RIB candidate installed from a stale route is fresh.
        CandidateLosesStaleness,
        /// Marking one peer's routes stale marks every equal route.
        StalenessReachesOthers,
        /// Withdrawing a route takes the peer's other routes with the same
        /// attributes with it.
        WithdrawalTakesSharers,
        /// Replacing a route changes the peer's other routes that had the
        /// same attributes.
        ReplacementReachesSharers,
        /// The tables are right, and a route that is gone is not withdrawn
        /// from the peers.
        WithdrawalNotSent,
    }

    #[derive(Debug, Clone)]
    pub(super) struct OldAdjRibIn<A: IpAddress> {
        pub(super) routes: BTreeMap<Nlri<A>, Arc<OldRoute<A>>>,
    }

    impl<A: IpAddress> OldAdjRibIn<A> {
        pub(super) fn new() -> Self {
            Self {
                routes: BTreeMap::new(),
            }
        }

        pub(super) fn mark_all_stale(&mut self) {
            for route in self.routes.values_mut() {
                Arc::make_mut(route).staleness = Staleness::GrStale;
            }
        }
    }

    #[derive(Debug, Clone)]
    pub(super) struct OldCandidates<A: IpAddress> {
        pub(super) routes: Vec<(PeerId, Arc<OldRoute<A>>)>,
        pub(super) winner: Option<usize>,
    }

    #[derive(Debug, Clone)]
    pub(super) struct OldLocRib<A: IpAddress> {
        pub(super) candidates: BTreeMap<Nlri<A>, OldCandidates<A>>,
    }

    impl<A: IpAddress> OldLocRib<A> {
        pub(super) fn new() -> Self {
            Self {
                candidates: BTreeMap::new(),
            }
        }

        pub(super) fn insert(&mut self, peer: PeerId, route: Arc<OldRoute<A>>) {
            let entry = self.candidates.entry(route.nlri).or_insert(OldCandidates {
                routes: Vec::new(),
                winner: None,
            });
            match entry.routes.iter_mut().find(|(p, _)| *p == peer) {
                Some(slot) => slot.1 = route,
                None => entry.routes.push((peer, route)),
            }
            entry.select();
        }

        pub(super) fn withdraw(&mut self, peer: PeerId, nlri: Nlri<A>) {
            let Some(entry) = self.candidates.get_mut(&nlri) else {
                return;
            };
            entry.routes.retain(|(p, _)| *p != peer);
            if entry.routes.is_empty() {
                self.candidates.remove(&nlri);
            } else {
                entry.select();
            }
        }

        pub(super) fn best(&self, nlri: Nlri<A>) -> Option<&(PeerId, Arc<OldRoute<A>>)> {
            let entry = self.candidates.get(&nlri)?;
            entry.winner.map(|i| &entry.routes[i])
        }
    }

    impl<A: IpAddress> OldCandidates<A> {
        fn select(&mut self) {
            let routes: Vec<(PeerId, Route<A>)> = self
                .routes
                .iter()
                .map(|(p, r)| (*p, r.to_route()))
                .collect();
            self.winner = ironbgp_rib::best_path::select_best_among(
                routes.iter().map(|(p, r)| (p, r.view())),
                &FixedOracle,
            )
            .map(|(peer, _)| routes.iter().position(|(p, _)| *p == peer).unwrap());
        }
    }
}

use before::{OldAdjRibIn, OldLocRib, OldRoute, Planted};

/// The import policies a peer can be given. Applied to an UPDATE of several
/// prefixes, `Split` and `RejectSome` treat them differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rules {
    AcceptAll,
    /// Adds a community to every route.
    Tag,
    /// LOCAL_PREF 300 for even prefixes, MED 9 for odd ones.
    Split,
    /// Rejects odd prefixes.
    RejectSome,
    RejectAll,
}

/// Matches the prefixes of even index.
struct Even;

impl<R: BgpRoute> Condition<R> for Even {
    fn matches(&self, route: &R) -> bool {
        index_of(route.nlri()).is_multiple_of(2)
    }
}

fn policy<R: BgpRoute + 'static>(rules: Rules) -> Policy<R> {
    let accept = PolicyBuilder::new(DefaultAction::Accept);
    match rules {
        Rules::AcceptAll => accept.build(),
        Rules::Tag => accept
            .term(
                AnyCondition,
                ActionSequence::new()
                    .then(AddCommunity::new(IMPORT_TAG))
                    .then(Accept),
            )
            .build(),
        Rules::Split => accept
            .term(
                Even,
                ActionSequence::new()
                    .then(SetLocalPref::new(LocalPref::new(300)))
                    .then(Accept),
            )
            .term(
                AnyCondition,
                ActionSequence::new()
                    .then(SetMed::new(Med::new(9)))
                    .then(Accept),
            )
            .build(),
        Rules::RejectSome => accept.term(Even, Accept).term(AnyCondition, Reject).build(),
        Rules::RejectAll => PolicyBuilder::new(DefaultAction::Reject).build(),
    }
}

/// [`policy`] for the model: whether the route is accepted, edited in place.
fn old_policy<A: IpAddress>(rules: Rules, route: &mut OldRoute<A>) -> bool {
    let even = index_of(route.nlri).is_multiple_of(2);
    match rules {
        Rules::AcceptAll => true,
        Rules::Tag => {
            let rare = Arc::make_mut(route.rare.get_or_insert_with(Arc::default));
            // RFC 4271 §5: an optional transitive attribute "not attached by
            // the originator" is partial; one that was there is updated.
            if rare.communities.is_empty() && route.peer_type != PeerType::Local {
                rare.partial.set(PartialBits::COMMUNITIES, true);
            }
            if !rare.communities.contains(&IMPORT_TAG) {
                rare.communities.push(IMPORT_TAG);
            }
            true
        }
        Rules::Split if even => {
            route.local_pref = Some(LocalPref::new(300));
            true
        }
        Rules::Split => {
            route.med = Some(Med::new(9));
            true
        }
        Rules::RejectSome => even,
        Rules::RejectAll => false,
    }
}

/// The attributes one UPDATE (or origination) carries but for the next hop:
/// few values each, so that UPDATEs often repeat a set, or differ from one in
/// a single attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Attrs {
    origin: Origin,
    extra_hops: u8,
    med: Option<u8>,
    local_pref: Option<u8>,
    community: u8,
    large: bool,
    aggregate: bool,
    /// The community attributes it has are received with the Partial bit.
    partial: bool,
}

const PLAIN: Attrs = Attrs {
    origin: Origin::Igp,
    extra_hops: 0,
    med: None,
    local_pref: None,
    community: 1,
    large: false,
    aggregate: false,
    partial: false,
};

impl Attrs {
    fn as_path(self, peer: usize) -> AsPath {
        let mut asns = Vec::new();
        if peer_type(peer) == PeerType::External {
            asns.push(Asn::new(PEERS[peer].1));
        }
        asns.extend((0..self.extra_hops).map(|k| Asn::new(64700 + u32::from(k))));
        if asns.is_empty() {
            AsPath::new()
        } else {
            AsPath::from_segments(vec![AsPathSegment::Sequence(asns)])
        }
    }

    fn rare(self) -> RareAttrs {
        let mut rare = RareAttrs {
            atomic_aggregate: self.aggregate,
            ..RareAttrs::default()
        };
        if self.community > 0 {
            rare.communities = vec![Community::from_parts(64512, u16::from(self.community))];
        }
        if self.large {
            rare.large_communities = vec![LargeCommunity::new(LOCAL_AS, 1, 2)].into();
        }
        if self.partial {
            rare.partial
                .set(PartialBits::COMMUNITIES, self.community > 0);
            rare.partial.set(PartialBits::LARGE_COMMUNITIES, self.large);
        }
        rare
    }

    /// As path attributes, less the next hop and the NLRI attributes.
    fn on_the_wire(self, peer: usize) -> Vec<PathAttribute> {
        let mut attrs = vec![
            PathAttribute::Origin(self.origin),
            PathAttribute::AsPath(self.as_path(peer)),
        ];
        if let Some(med) = self.med {
            attrs.push(PathAttribute::Med(u32::from(med)));
        }
        if let Some(lp) = self.local_pref {
            attrs.push(PathAttribute::LocalPref(100 + u32::from(lp)));
        }
        let rare = self.rare();
        if rare.atomic_aggregate {
            attrs.push(PathAttribute::AtomicAggregate);
        }
        if !rare.communities.is_empty() {
            attrs.push(PathAttribute::Communities(rare.communities));
        }
        if !rare.large_communities.is_empty() {
            attrs.push(PathAttribute::LargeCommunities(rare.large_communities));
        }
        if !rare.partial.is_empty() {
            attrs.push(PathAttribute::PartialBits(rare.partial));
        }
        attrs
    }
}

/// One UPDATE. A prefix is named once: `normalised` sees to it.
#[derive(Debug, Clone, Default)]
struct Update {
    withdrawn: Vec<u8>,
    /// MP_UNREACH_NLRI, IPv6.
    withdrawn_v6: Vec<u8>,
    /// The NLRI field, with NEXT_HOP `v4_next_hop(.1)`.
    classic: (Vec<u8>, u8),
    /// MP_REACH_NLRI for IPv4 (`true`) or IPv6: an UPDATE has at most one.
    mp: Option<(bool, Vec<u8>, u8)>,
}

impl Update {
    fn normalised(mut self) -> Self {
        let mut seen = Vec::new();
        let mut once = |list: &mut Vec<u8>| {
            list.retain(|p| {
                let new = !seen.contains(p);
                seen.push(*p);
                new
            });
        };
        let mut seen_v6 = Vec::new();
        let mut once_v6 = |list: &mut Vec<u8>| {
            list.retain(|p| {
                let new = *p < V6_PREFIXES && !seen_v6.contains(p);
                seen_v6.push(*p);
                new
            });
        };
        once(&mut self.classic.0);
        match &mut self.mp {
            Some((true, prefixes, _)) => once(prefixes),
            Some((false, prefixes, _)) => once_v6(prefixes),
            None => {}
        }
        if self.mp.as_ref().is_some_and(|(_, p, _)| p.is_empty()) {
            self.mp = None;
        }
        once(&mut self.withdrawn);
        once_v6(&mut self.withdrawn_v6);
        self
    }

    fn message(&self, peer: usize, attrs: Attrs) -> UpdateMessage {
        let announces = !self.classic.0.is_empty() || self.mp.is_some();
        let mut attributes = if announces {
            attrs.on_the_wire(peer)
        } else {
            Vec::new()
        };
        if !self.classic.0.is_empty() {
            attributes.push(PathAttribute::NextHop(v4_next_hop(self.classic.1)));
        }
        match &self.mp {
            Some((true, prefixes, nh)) => {
                attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
                    afi_safi: AfiSafi::IPV4_UNICAST,
                    next_hop: NextHop::V4(v4_next_hop(*nh)),
                    prefixes: prefixes.iter().map(|&p| Prefix::V4(v4_prefix(p))).collect(),
                }));
            }
            Some((false, prefixes, nh)) => {
                attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    next_hop: NextHop::V6(v6_next_hop(*nh)),
                    prefixes: prefixes.iter().map(|&p| Prefix::V6(v6_prefix(p))).collect(),
                }));
            }
            None => {}
        }
        if !self.withdrawn_v6.is_empty() {
            attributes.push(PathAttribute::MpUnreachNlri(MpUnreachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                prefixes: self
                    .withdrawn_v6
                    .iter()
                    .map(|&p| Prefix::V6(v6_prefix(p)))
                    .collect(),
            }));
        }
        UpdateMessage {
            withdrawn: self.withdrawn.iter().map(|&p| v4_prefix(p)).collect(),
            attributes,
            announced: self.classic.0.iter().map(|&p| v4_prefix(p)).collect(),
        }
    }

    fn is_empty(&self) -> bool {
        self.withdrawn.is_empty()
            && self.withdrawn_v6.is_empty()
            && self.classic.0.is_empty()
            && self.mp.is_none()
    }
}

#[derive(Debug, Clone)]
enum Op {
    Update {
        peer: usize,
        update: Update,
        attrs: Attrs,
    },
    /// The session drops without a NOTIFICATION: a Graceful Restart peer's
    /// routes are kept, stale (RFC 4724 §4.2).
    LoseUnclean {
        peer: usize,
    },
    /// The operator stops it: its routes are deleted (RFC 4271 §8.2.2).
    LoseOperator {
        peer: usize,
    },
    /// The Restart Time ends before the peer is back.
    RestartTimeEnds {
        peer: usize,
    },
    Establish {
        peer: usize,
    },
    EndOfRib {
        peer: usize,
        v6: bool,
    },
    /// The peer's import policy changes, and its routes are judged again.
    Policy {
        peer: usize,
        rules: Rules,
    },
    Originate {
        v6: bool,
        prefixes: Vec<u8>,
        next_hop: u8,
        attrs: Attrs,
    },
    WithdrawOriginated {
        v6: bool,
        prefixes: Vec<u8>,
    },
}

fn attrs() -> impl Strategy<Value = Attrs> {
    (
        prop_oneof![3 => Just(Origin::Igp), 1 => Just(Origin::Incomplete)],
        0u8..3,
        proptest::option::of(0u8..2),
        proptest::option::of(0u8..2),
        0u8..3,
        any::<bool>(),
        prop_oneof![4 => Just(false), 1 => Just(true)],
        prop_oneof![4 => Just(false), 1 => Just(true)],
    )
        .prop_map(
            |(origin, extra_hops, med, local_pref, community, large, aggregate, partial)| Attrs {
                origin,
                extra_hops,
                med,
                local_pref,
                community,
                large,
                aggregate,
                partial,
            },
        )
}

/// Attributes that are `PLAIN`, or differ from it in one attribute: routes
/// that nearly share a record.
fn nearly_plain() -> impl Strategy<Value = Attrs> {
    (0u8..9).prop_map(|which| {
        let mut attrs = PLAIN;
        match which {
            0 => attrs.origin = Origin::Egp,
            1 => attrs.extra_hops = 1,
            2 => attrs.med = Some(1),
            3 => attrs.local_pref = Some(1),
            4 => attrs.community = 2,
            5 => attrs.large = true,
            6 => attrs.aggregate = true,
            7 => attrs.partial = true,
            _ => {}
        }
        attrs
    })
}

fn prefixes(most: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(0..V4_PREFIXES, 0..=most)
}

fn update() -> impl Strategy<Value = Update> {
    (
        prefixes(2),
        prefixes(1),
        (prefixes(5), 0u8..4),
        proptest::option::of((any::<bool>(), prefixes(5), 0u8..4)),
    )
        .prop_map(|(withdrawn, withdrawn_v6, classic, mp)| {
            Update {
                withdrawn,
                withdrawn_v6,
                classic,
                mp,
            }
            .normalised()
        })
}

/// One prefix announced or withdrawn alone, in any encoding.
fn one_prefix() -> impl Strategy<Value = Update> {
    (0u8..4, 0..V4_PREFIXES, 0u8..4).prop_map(|(how, prefix, nh)| {
        let mut update = Update::default();
        match how {
            0 => update.classic = (vec![prefix], nh),
            1 => update.mp = Some((true, vec![prefix], nh)),
            2 => update.mp = Some((false, vec![prefix], nh)),
            _ if nh < 2 => update.withdrawn = vec![prefix],
            _ => update.withdrawn_v6 = vec![prefix],
        }
        update.normalised()
    })
}

fn op() -> impl Strategy<Value = Op> {
    let peer = 0..PEERS.len();
    let any_attrs = || prop_oneof![attrs(), nearly_plain()];
    prop_oneof![
        6 => (peer.clone(), update(), any_attrs())
            .prop_map(|(peer, update, attrs)| Op::Update { peer, update, attrs }),
        6 => (peer.clone(), one_prefix(), any_attrs())
            .prop_map(|(peer, update, attrs)| Op::Update { peer, update, attrs }),
        2 => peer.clone().prop_map(|peer| Op::LoseUnclean { peer }),
        1 => peer.clone().prop_map(|peer| Op::LoseOperator { peer }),
        1 => peer.clone().prop_map(|peer| Op::RestartTimeEnds { peer }),
        3 => peer.clone().prop_map(|peer| Op::Establish { peer }),
        2 => (peer.clone(), any::<bool>()).prop_map(|(peer, v6)| Op::EndOfRib { peer, v6 }),
        2 => (
            peer,
            prop_oneof![
                Just(Rules::AcceptAll),
                Just(Rules::Tag),
                Just(Rules::Split),
                Just(Rules::RejectSome),
                Just(Rules::RejectAll),
            ],
        )
            .prop_map(|(peer, rules)| Op::Policy { peer, rules }),
        3 => (any::<bool>(), prefixes(4), 0u8..4, any_attrs())
            .prop_map(|(v6, prefixes, next_hop, attrs)| Op::Originate {
                v6, prefixes, next_hop,
                // An originator's attributes are complete.
                attrs: Attrs { partial: false, ..attrs },
            }),
        1 => (any::<bool>(), prefixes(4))
            .prop_map(|(v6, prefixes)| Op::WithdrawOriginated { v6, prefixes }),
    ]
}

/// A route's every field, however it is stored.
#[derive(Debug, Clone, PartialEq)]
struct Fields<A: IpAddress> {
    nlri: Nlri<A>,
    origin: Origin,
    as_path: AsPath,
    next_hop: Option<NextHop>,
    local_pref: Option<LocalPref>,
    med: Option<Med>,
    peer_type: PeerType,
    peer_bgp_id: Option<Ipv4Addr>,
    rare: RareAttrs,
    staleness: Staleness,
}

impl<A: IpAddress> Fields<A> {
    fn new_storage(route: RouteRef<'_, A>) -> Self {
        Self {
            nlri: route.nlri(),
            origin: route.origin(),
            as_path: (**route.as_path()).clone(),
            next_hop: route.next_hop(),
            local_pref: route.local_pref(),
            med: route.med(),
            peer_type: route.peer_type(),
            peer_bgp_id: route.peer_bgp_id(),
            rare: route.rare_or_default().clone(),
            staleness: route.staleness(),
        }
    }

    fn old_storage(route: &OldRoute<A>) -> Self {
        Self {
            nlri: route.nlri,
            origin: route.origin,
            as_path: (*route.as_path).clone(),
            next_hop: route.next_hop,
            local_pref: route.local_pref,
            med: route.med,
            peer_type: route.peer_type,
            peer_bgp_id: route.peer_bgp_id,
            rare: route.rare.as_deref().cloned().unwrap_or_default(),
            staleness: route.staleness,
        }
    }
}

/// What a prefix ends up as: its candidates by peer, and the selected peer.
type Selected<A> = BTreeMap<Nlri<A>, (BTreeMap<IpAddr, Fields<A>>, Option<IpAddr>)>;

/// One family's tables in the old storage.
struct OldTables<A: IpAddress> {
    adj_ribs_in: Vec<OldAdjRibIn<A>>,
    loc_rib: OldLocRib<A>,
    planted: Option<Planted>,
}

impl<A: IpAddress> OldTables<A> {
    fn new(planted: Option<Planted>) -> Self {
        Self {
            adj_ribs_in: vec![OldAdjRibIn::new(); PEERS.len()],
            loc_rib: OldLocRib::new(),
            planted,
        }
    }

    /// The old import: the route is stored in the Adj-RIB-In, policy runs on
    /// a copy, and the Loc-RIB shares the stored one if the copy is as it was.
    fn import(&mut self, peer: usize, raw: &Arc<OldRoute<A>>, rules: Rules) {
        let mut route = (**raw).clone();
        let accepted = old_policy(rules, &mut route);
        if self.planted == Some(Planted::PolicyEditsShared) && accepted {
            let mut edited = route.clone();
            edited.staleness = raw.staleness;
            self.adj_ribs_in[peer]
                .routes
                .insert(raw.nlri, Arc::new(edited));
        }
        if self.planted == Some(Planted::CandidateLosesStaleness) {
            route.staleness = Staleness::Fresh;
        }
        let id = PeerId::from(ip(peer));
        if accepted {
            let candidate = if route == **raw {
                Arc::clone(raw)
            } else {
                Arc::new(route)
            };
            self.loc_rib.insert(id, candidate);
        } else {
            self.loc_rib.withdraw(id, raw.nlri);
        }
    }

    fn announce(&mut self, peer: usize, route: OldRoute<A>, rules: Rules) {
        let raw = Arc::new(route);
        let replaced = self.adj_ribs_in[peer]
            .routes
            .insert(raw.nlri, Arc::clone(&raw));
        if self.planted == Some(Planted::ReplacementReachesSharers)
            && let Some(old) = replaced
        {
            for (nlri, other) in &mut self.adj_ribs_in[peer].routes {
                if same_attributes(other, &old) {
                    *other = Arc::new(OldRoute {
                        nlri: *nlri,
                        ..(*raw).clone()
                    });
                }
            }
        }
        self.import(peer, &raw, rules);
    }

    fn withdraw(&mut self, peer: usize, nlri: Nlri<A>) {
        let id = PeerId::from(ip(peer));
        let removed = self.adj_ribs_in[peer].routes.remove(&nlri);
        self.loc_rib.withdraw(id, nlri);
        if self.planted == Some(Planted::WithdrawalTakesSharers)
            && let Some(removed) = removed
        {
            self.adj_ribs_in[peer]
                .routes
                .retain(|_, other| !same_attributes(other, &removed));
        }
    }

    /// Every route of the peer judged again.
    fn reimport(&mut self, peer: usize, rules: Rules) {
        let held: Vec<_> = self.adj_ribs_in[peer].routes.values().cloned().collect();
        for raw in held {
            self.import(peer, &raw, rules);
        }
    }

    /// Withdraws the peer's stale routes.
    fn sweep_stale(&mut self, peer: usize) {
        let stale: Vec<_> = self.adj_ribs_in[peer]
            .routes
            .values()
            .filter(|r| r.staleness.is_stale())
            .map(|r| r.nlri)
            .collect();
        for nlri in stale {
            self.withdraw(peer, nlri);
        }
    }

    /// RFC 4724 §4.2 for a peer that did not negotiate the "N" bit: routes
    /// stale from an earlier loss go, the rest are marked and kept.
    fn retain_stale(&mut self, peer: usize, rules: Rules) {
        self.sweep_stale(peer);
        self.adj_ribs_in[peer].mark_all_stale();
        if self.planted == Some(Planted::StalenessReachesOthers) {
            let marked: Vec<_> = self.adj_ribs_in[peer].routes.values().cloned().collect();
            for table in &mut self.adj_ribs_in {
                for other in table.routes.values_mut() {
                    if marked.iter().any(|m| m.rare == other.rare) {
                        Arc::make_mut(other).staleness = Staleness::GrStale;
                    }
                }
            }
        }
        self.reimport(peer, rules);
    }

    fn delete_all(&mut self, peer: usize) {
        let held: Vec<_> = self.adj_ribs_in[peer].routes.keys().copied().collect();
        for nlri in held {
            self.withdraw(peer, nlri);
        }
    }

    fn selected(&self) -> Selected<A> {
        self.loc_rib
            .candidates
            .iter()
            .map(|(nlri, entry)| {
                let candidates = entry
                    .routes
                    .iter()
                    .map(|(p, r)| (p.ip(), Fields::old_storage(r)))
                    .collect();
                let best = self.loc_rib.best(*nlri).map(|(p, _)| p.ip());
                (*nlri, (candidates, best))
            })
            .collect()
    }

    fn received(&self) -> BTreeMap<(IpAddr, Nlri<A>), Fields<A>> {
        self.adj_ribs_in
            .iter()
            .enumerate()
            .flat_map(|(peer, table)| {
                table
                    .routes
                    .iter()
                    .map(move |(n, r)| ((ip(peer), *n), Fields::old_storage(r)))
            })
            .collect()
    }
}

/// Equal in every field but the prefix.
fn same_attributes<A: IpAddress>(a: &OldRoute<A>, b: &OldRoute<A>) -> bool {
    *a == OldRoute {
        nlri: a.nlri,
        ..b.clone()
    }
}

/// A speaker over the old storage.
struct Model {
    v4: OldTables<Ipv4Addr>,
    v6: OldTables<Ipv6Addr>,
    rules: [Rules; 4],
    up: [bool; 4],
    /// What each peer has been sent and not had withdrawn: the attributes. A
    /// route that would be the same UPDATE is not sent again (RFC 4271 §9.2).
    held: BTreeMap<(IpAddr, String), String>,
}

impl Model {
    fn new(planted: Option<Planted>) -> Self {
        Self {
            v4: OldTables::new(planted),
            v6: OldTables::new(planted),
            rules: [Rules::AcceptAll; 4],
            up: [true; 4],
            held: BTreeMap::new(),
        }
    }

    fn received<A: IpAddress>(
        nlri: Nlri<A>,
        peer: usize,
        next_hop: NextHop,
        attrs: Attrs,
    ) -> OldRoute<A> {
        // RFC 4271 §5.1.5: LOCAL_PREF from an external peer is ignored.
        let internal = peer_type(peer) == PeerType::Internal;
        OldRoute {
            nlri,
            origin: attrs.origin,
            as_path: Arc::new(attrs.as_path(peer)),
            next_hop: Some(next_hop),
            local_pref: attrs
                .local_pref
                .filter(|_| internal)
                .map(|lp| LocalPref::new(100 + u32::from(lp))),
            med: attrs.med.map(|m| Med::new(u32::from(m))),
            peer_type: peer_type(peer),
            peer_bgp_id: Some(PEERS[peer].0),
            rare: attrs.rare().into_shared(),
            staleness: Staleness::Fresh,
        }
    }

    fn update(&mut self, peer: usize, update: &Update, attrs: Attrs) {
        let rules = self.rules[peer];
        let one_next_hop = self.v4.planted == Some(Planted::OneNextHopPerUpdate);
        for &p in &update.withdrawn {
            self.v4.withdraw(peer, v4_prefix(p));
        }
        let classic_nh = NextHop::V4(v4_next_hop(update.classic.1));
        for &p in &update.classic.0 {
            let route = Self::received(v4_prefix(p), peer, classic_nh, attrs);
            self.v4.announce(peer, route, rules);
        }
        for &p in &update.withdrawn_v6 {
            self.v6.withdraw(peer, v6_prefix(p));
        }
        match &update.mp {
            Some((true, prefixes, nh)) => {
                let nh = if one_next_hop && !update.classic.0.is_empty() {
                    classic_nh
                } else {
                    NextHop::V4(v4_next_hop(*nh))
                };
                for &p in prefixes {
                    let route = Self::received(v4_prefix(p), peer, nh, attrs);
                    self.v4.announce(peer, route, rules);
                }
            }
            Some((false, prefixes, nh)) => {
                let nh = if one_next_hop && !update.classic.0.is_empty() {
                    classic_nh
                } else {
                    NextHop::V6(v6_next_hop(*nh))
                };
                for &p in prefixes {
                    let route = Self::received(v6_prefix(p), peer, nh, attrs);
                    self.v6.announce(peer, route, rules);
                }
            }
            None => {}
        }
    }

    fn delete_all(&mut self, peer: usize) {
        self.v4.delete_all(peer);
        self.v6.delete_all(peer);
    }

    fn session_ends(&mut self, peer: usize) {
        self.up[peer] = false;
        self.held.retain(|(to, _), _| *to != ip(peer));
    }

    fn apply(&mut self, op: &Op) {
        match op {
            Op::Update {
                peer,
                update,
                attrs,
            } => {
                if self.up[*peer] {
                    self.update(*peer, update, *attrs);
                }
            }
            &Op::LoseUnclean { peer } if self.up[peer] => {
                if PEERS[peer].2 {
                    self.v4.retain_stale(peer, self.rules[peer]);
                    self.v6.retain_stale(peer, self.rules[peer]);
                } else {
                    self.delete_all(peer);
                }
                self.session_ends(peer);
            }
            &Op::LoseOperator { peer } if self.up[peer] => {
                self.delete_all(peer);
                self.session_ends(peer);
            }
            &Op::RestartTimeEnds { peer } if !self.up[peer] => self.delete_all(peer),
            &Op::Establish { peer } => self.up[peer] = true,
            &Op::EndOfRib { peer, v6 } if self.up[peer] => {
                if v6 {
                    self.v6.sweep_stale(peer);
                } else {
                    self.v4.sweep_stale(peer);
                }
            }
            &Op::Policy { peer, rules } => {
                self.rules[peer] = rules;
                self.v4.reimport(peer, rules);
                self.v6.reimport(peer, rules);
            }
            Op::Originate {
                v6,
                prefixes,
                next_hop,
                attrs,
            } => {
                let local = PeerId::from(LOCAL_ORIGIN_PEER);
                for &p in prefixes {
                    if *v6 {
                        let route = originated(v6_prefix(p % V6_PREFIXES), *v6, *next_hop, *attrs);
                        self.v6.loc_rib.insert(local, Arc::new(route));
                    } else {
                        let route = originated(v4_prefix(p), *v6, *next_hop, *attrs);
                        self.v4.loc_rib.insert(local, Arc::new(route));
                    }
                }
            }
            Op::WithdrawOriginated { v6, prefixes } => {
                let local = PeerId::from(LOCAL_ORIGIN_PEER);
                for &p in prefixes {
                    if *v6 {
                        self.v6.loc_rib.withdraw(local, v6_prefix(p % V6_PREFIXES));
                    } else {
                        self.v4.loc_rib.withdraw(local, v4_prefix(p));
                    }
                }
            }
            Op::LoseUnclean { .. }
            | Op::LoseOperator { .. }
            | Op::RestartTimeEnds { .. }
            | Op::EndOfRib { .. } => {}
        }
    }

    /// What `peer` is to hold for each prefix, from the best routes as they
    /// are: not a route back to its source, nor an internal peer's to another
    /// (RFC 4271 §9.2), and the rest as the export transforms make them.
    fn exports(&self, state: &DaemonState, peer: usize) -> BTreeMap<String, String> {
        let to = PeerId::from(ip(peer));
        let to_type = peer_type(peer);
        let mut exports = BTreeMap::new();
        let members = std::collections::BTreeSet::new();
        let blocked = |from: PeerId, kind: PeerType| {
            from == to || (kind == PeerType::Internal && to_type == PeerType::Internal)
        };
        for i in 0..V4_PREFIXES {
            let Some((from, best)) = self.v4.loc_rib.best(v4_prefix(i)) else {
                continue;
            };
            if blocked(*from, best.peer_type) {
                continue;
            }
            let best = best.to_route();
            let export = export_route_v4(
                best.view(),
                &Policy::new(DefaultAction::Accept),
                to,
                to_type,
                LOCAL_AS,
                LOCAL_AS,
                &members,
                state.rib.own_next_hop_v4(&ip(peer)),
                state.rib.next_hop_treatment_v4(&ip(peer)),
            );
            if let Export::Send(route) = export {
                let attributes = route_to_attributes(&route, to_type, false);
                exports.insert(v4_prefix(i).to_string(), shown(&attributes, None));
            }
        }
        for i in 0..V6_PREFIXES {
            let Some((from, best)) = self.v6.loc_rib.best(v6_prefix(i)) else {
                continue;
            };
            if blocked(*from, best.peer_type) {
                continue;
            }
            let best = best.to_route();
            let export = export_route_v6(
                best.view(),
                &Policy::new(DefaultAction::Accept),
                to,
                to_type,
                LOCAL_AS,
                LOCAL_AS,
                &members,
                state.rib.own_next_hop_v6(&ip(peer)),
                state.rib.next_hop_treatment_v6(&ip(peer)),
            );
            if let Export::Send(route) = export {
                let (attributes, mp) = route_v6_to_attributes(&route, to_type, false);
                exports.insert(
                    v6_prefix(i).to_string(),
                    shown(&attributes, Some(mp.next_hop)),
                );
            }
        }
        exports
    }

    /// The changes each peer that is up must have been sent since the last
    /// call: per prefix, its new attributes or `withdrawn`.
    fn sent(&mut self, state: &DaemonState) -> BTreeMap<(IpAddr, String), String> {
        let mut sent = BTreeMap::new();
        for peer in (0..PEERS.len()).filter(|&p| self.up[p]) {
            let exports = self.exports(state, peer);
            let gone: Vec<_> = self
                .held
                .keys()
                .filter(|(to, prefix)| *to == ip(peer) && !exports.contains_key(prefix))
                .cloned()
                .collect();
            for key in gone {
                self.held.remove(&key);
                if self.v4.planted != Some(Planted::WithdrawalNotSent) {
                    sent.insert(key, "withdrawn".to_owned());
                }
            }
            for (prefix, export) in exports {
                let key = (ip(peer), prefix);
                if self.held.get(&key) != Some(&export) {
                    sent.insert(key.clone(), export.clone());
                    self.held.insert(key, export);
                }
            }
        }
        sent
    }
}

/// An UPDATE's attributes, less the NLRI attributes, as text.
fn shown(attributes: &[PathAttribute], mp_next_hop: Option<NextHop>) -> String {
    let mut shown: Vec<String> = attributes
        .iter()
        .filter(|a| {
            !matches!(
                a,
                PathAttribute::MpReachNlri(_) | PathAttribute::MpUnreachNlri(_)
            )
        })
        .map(|a| format!("{a:?}"))
        .collect();
    shown.sort();
    if let Some(nh) = mp_next_hop {
        shown.push(format!("{nh:?}"));
    }
    shown.join(" ")
}

/// The route an origination makes, in the old storage.
fn originated<A: IpAddress>(nlri: Nlri<A>, v6: bool, next_hop: u8, attrs: Attrs) -> OldRoute<A> {
    OldRoute {
        nlri,
        origin: attrs.origin,
        as_path: Arc::new(AsPath::new()),
        next_hop: Some(if v6 {
            NextHop::V6(v6_next_hop(next_hop))
        } else {
            NextHop::V4(v4_next_hop(next_hop))
        }),
        local_pref: attrs
            .local_pref
            .map(|lp| LocalPref::new(100 + u32::from(lp))),
        med: attrs.med.map(|m| Med::new(u32::from(m))),
        peer_type: PeerType::Local,
        peer_bgp_id: None,
        rare: attrs.rare().into_shared(),
        staleness: Staleness::Fresh,
    }
}

fn capabilities(graceful_restart: bool) -> Vec<Capability> {
    let families = [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST];
    let mut caps: Vec<_> = families.map(Capability::MultiProtocol).into();
    if graceful_restart {
        caps.push(Capability::GracefulRestart {
            restart_flags: 0,
            restart_time: 120,
            families: families
                .map(|afi_safi| GracefulRestartFamily {
                    afi_safi,
                    forwarding_preserved: true,
                })
                .into(),
        });
    }
    caps
}

/// The daemon under test.
struct Daemon {
    state: DaemonState,
    receivers: Receivers,
    up: [bool; 4],
}

impl Daemon {
    fn new() -> Self {
        let peers: Vec<_> = PEERS
            .iter()
            .map(|&(a, asn, _)| (IpAddr::V4(a), asn))
            .collect();
        let (mut state, receivers) = crate::daemon::tests::make_state(LOCAL_AS, &peers);
        state.set_oracles(FixedOracle, FixedOracle);
        Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8:ffff::1".parse().unwrap());
        let mut daemon = Self {
            state,
            receivers,
            up: [false; 4],
        };
        for peer in 0..PEERS.len() {
            daemon.establish(peer);
        }
        daemon.sent();
        daemon
    }

    fn establish(&mut self, peer: usize) {
        if self.up[peer] {
            return;
        }
        let (addr, asn, gr) = PEERS[peer];
        self.state.on_established(
            IpAddr::V4(addr),
            addr,
            peer_type(peer),
            asn,
            90,
            &capabilities(gr),
            None,
        );
        self.up[peer] = true;
    }

    fn receive(&mut self, peer: usize, msg: UpdateMessage) {
        if self.up[peer] {
            let refused = self.state.on_route_update(ip(peer), msg);
            assert!(refused.is_none(), "a valid UPDATE was refused: {refused:?}");
        }
    }

    fn lose(&mut self, peer: usize, reason: TerminationReason) {
        if self.up[peer] {
            self.state.on_terminated(ip(peer), reason, true);
            self.up[peer] = false;
        }
    }

    fn apply(&mut self, op: &Op) {
        match op {
            Op::Update {
                peer,
                update,
                attrs,
            } => {
                // An UPDATE with nothing in it would be an End-of-RIB.
                if !update.is_empty() {
                    self.receive(*peer, update.message(*peer, *attrs));
                }
            }
            &Op::LoseUnclean { peer } => self.lose(peer, TerminationReason::Unclean),
            &Op::LoseOperator { peer } => self.lose(peer, TerminationReason::OperatorStop(None)),
            &Op::RestartTimeEnds { peer } => {
                if !self.up[peer] && self.state.gr.deadlines.remove(&ip(peer)).is_some() {
                    self.state.on_gr_deadline_expired(ip(peer));
                }
            }
            &Op::Establish { peer } => self.establish(peer),
            &Op::EndOfRib { peer, v6 } => self.receive(
                peer,
                // RFC 4724 §2: the empty UPDATE, or an empty MP_UNREACH_NLRI.
                UpdateMessage {
                    withdrawn: vec![],
                    attributes: v6
                        .then(|| {
                            PathAttribute::MpUnreachNlri(MpUnreachNlri {
                                afi_safi: AfiSafi::IPV6_UNICAST,
                                prefixes: vec![],
                            })
                        })
                        .into_iter()
                        .collect(),
                    announced: vec![],
                },
            ),
            &Op::Policy { peer, rules } => {
                self.state.import_policies.insert(ip(peer), policy(rules));
                self.state
                    .import_policies_v6
                    .insert(ip(peer), policy(rules));
                self.state.reevaluate_all_import_policies();
            }
            Op::Originate {
                v6,
                prefixes,
                next_hop,
                attrs,
            } => {
                if *v6 {
                    let routes = prefixes.iter().map(|&p| {
                        originated(v6_prefix(p % V6_PREFIXES), true, *next_hop, *attrs).to_route()
                    });
                    self.state.originate_routes_v6(routes.collect());
                } else {
                    let routes = prefixes
                        .iter()
                        .map(|&p| originated(v4_prefix(p), false, *next_hop, *attrs).to_route());
                    self.state.originate_routes(routes.collect());
                }
            }
            Op::WithdrawOriginated { v6, prefixes } => {
                if *v6 {
                    let nlris: Vec<_> = prefixes
                        .iter()
                        .map(|&p| v6_prefix(p % V6_PREFIXES))
                        .collect();
                    self.state.withdraw_originated_routes_v6(&nlris);
                } else {
                    let nlris: Vec<_> = prefixes.iter().map(|&p| v4_prefix(p)).collect();
                    self.state.withdraw_originated_routes(&nlris);
                }
            }
        }
    }

    /// What each peer was sent since the last call, per prefix. A prefix may
    /// be named once: each step changes it once at most.
    fn sent(&mut self) -> BTreeMap<(IpAddr, String), String> {
        self.state.flush_pending();
        let mut sent = BTreeMap::new();
        let mut put = |peer: IpAddr, prefix: String, what: String| {
            let twice = sent.insert((peer, prefix.clone()), what);
            assert!(
                twice.is_none(),
                "{prefix} was sent to {peer} twice in a step"
            );
        };
        for (peer, rx) in &mut self.receivers {
            while let Ok(msg) = rx.try_recv() {
                for n in &msg.withdrawn {
                    put(*peer, n.to_string(), "withdrawn".to_owned());
                }
                for n in &msg.announced {
                    put(*peer, n.to_string(), shown(&msg.attributes, None));
                }
                for attr in &msg.attributes {
                    match attr {
                        PathAttribute::MpReachNlri(mp) => {
                            for p in &mp.prefixes {
                                let Prefix::V6(n) = p else {
                                    panic!("{p:?} in an MP_REACH_NLRI sent");
                                };
                                let shown = shown(&msg.attributes, Some(mp.next_hop));
                                put(*peer, n.to_string(), shown);
                            }
                        }
                        PathAttribute::MpUnreachNlri(mp) => {
                            for p in &mp.prefixes {
                                let Prefix::V6(n) = p else {
                                    panic!("{p:?} in an MP_UNREACH_NLRI sent");
                                };
                                put(*peer, n.to_string(), "withdrawn".to_owned());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        sent
    }
}

fn received<'a, A: IpAddress + 'a>(
    tables: impl Iterator<Item = (&'a IpAddr, &'a AdjRibIn<A>)>,
) -> BTreeMap<(IpAddr, Nlri<A>), Fields<A>> {
    tables
        .flat_map(|(peer, table)| {
            table
                .routes()
                .map(move |(n, r)| ((*peer, *n), Fields::new_storage(r)))
        })
        .collect()
}

fn selected<A: IpAddress>(rib: &LocRib<A>, prefixes: impl Iterator<Item = Nlri<A>>) -> Selected<A> {
    prefixes
        .filter_map(|nlri| {
            let candidates: BTreeMap<_, _> = rib
                .candidates(&nlri)?
                .into_iter()
                .map(|(peer, route)| (peer.ip(), Fields::new_storage(route)))
                .collect();
            let best = rib.best_peer(&nlri).map(PeerId::ip);
            assert_eq!(
                rib.best(&nlri).map(Fields::new_storage),
                best.map(|p| candidates[&p].clone()),
                "{nlri}: the best route is its peer's candidate"
            );
            Some((nlri, (candidates, best)))
        })
        .collect()
}

fn assert_same(daemon: &mut Daemon, model: &mut Model, step: &str) {
    let state = &daemon.state;
    assert_eq!(
        received(state.adj_ribs_in.iter()),
        model.v4.received(),
        "{step}: IPv4 Adj-RIBs-In"
    );
    assert_eq!(
        received(state.adj_ribs_in_v6.iter()),
        model.v6.received(),
        "{step}: IPv6 Adj-RIBs-In"
    );
    assert_eq!(
        selected(&state.rib.loc_rib, (0..V4_PREFIXES).map(v4_prefix)),
        model.v4.selected(),
        "{step}: IPv4 Loc-RIB"
    );
    assert_eq!(
        selected(&state.rib.loc_rib_v6, (0..V6_PREFIXES).map(v6_prefix)),
        model.v6.selected(),
        "{step}: IPv6 Loc-RIB"
    );
    assert_eq!(state.rib.loc_rib.len(), model.v4.loc_rib.candidates.len());
    assert_eq!(
        state.rib.loc_rib_v6.len(),
        model.v6.loc_rib.candidates.len()
    );
    let expected = model.sent(&daemon.state);
    assert_eq!(daemon.sent(), expected, "{step}: UPDATEs sent");
}

fn run(ops: &[Op], planted: Option<Planted>) {
    let mut daemon = Daemon::new();
    let mut model = Model::new(planted);
    for (i, op) in ops.iter().enumerate() {
        daemon.apply(op);
        model.apply(op);
        let step = format!("step {i} {op:?}");
        assert_same(&mut daemon, &mut model, &step);
        assert_one_record_per_value(&daemon.state, &step);
    }
}

/// Where each record the stored routes read is, received and candidate.
fn records(state: &DaemonState) -> HashSet<usize> {
    fn place<A: IpAddress>(route: RouteRef<'_, A>) -> usize {
        // The field of the record that points at the path, not the path.
        std::ptr::from_ref(route.as_path()) as usize
    }
    fn candidates<A: IpAddress>(rib: &LocRib<A>) -> impl Iterator<Item = usize> + '_ {
        rib.best_routes()
            .filter_map(|(nlri, _)| rib.candidates(&nlri))
            .flatten()
            .map(|(_, route)| place(route))
            .collect::<Vec<_>>()
            .into_iter()
    }
    let v4 = state.adj_ribs_in.values().flat_map(AdjRibIn::routes);
    let v6 = state.adj_ribs_in_v6.values().flat_map(AdjRibIn::routes);
    v4.map(|(_, r)| place(r))
        .chain(v6.map(|(_, r)| place(r)))
        .chain(candidates(&state.rib.loc_rib))
        .chain(candidates(&state.rib.loc_rib_v6))
        .collect()
}

/// The originated routes of both families hold one record per distinct set of
/// attributes, found by looking at the attributes themselves, and the record
/// table knows of those and no other (gate 3).
fn assert_one_record_per_value(state: &DaemonState, step: &str) {
    fn values<A: IpAddress>(
        rib: &LocRib<A>,
        prefixes: impl Iterator<Item = Nlri<A>>,
    ) -> impl Iterator<Item = ironbgp_rib::RouteAttrs> {
        let local = PeerId::from(super::LOCAL_ORIGIN_PEER);
        prefixes.filter_map(move |n| Some(rib.candidate_of(&n, local)?.to_route().attrs))
    }
    let v4 = values(&state.rib.loc_rib, (0..V4_PREFIXES).map(v4_prefix));
    let v6 = values(&state.rib.loc_rib_v6, (0..V6_PREFIXES).map(v6_prefix));
    let mut distinct: Vec<ironbgp_rib::RouteAttrs> = Vec::new();
    for attrs in v4.chain(v6) {
        if !distinct.contains(&attrs) {
            distinct.push(attrs);
        }
    }
    assert_eq!(
        state.originated_records.len(),
        distinct.len(),
        "{step}: originated records"
    );
    state.check_originated_routes(0);
}

/// Gate 3: how many records the tables use as routes that share them are
/// announced, changed by policy, replaced, withdrawn and lost with their
/// session, counted by hand from the UPDATEs. That what no table uses is freed
/// is checked in `tests/rib_gauges.rs`, by the process's own count, and in
/// ironbgp-rib's `record_tests.rs`.
#[test]
fn records_go_with_the_last_route_that_uses_them() {
    let mut daemon = Daemon::new();
    let expect = |daemon: &mut Daemon, op: Op, records_used: usize, why: &str| {
        daemon.apply(&op);
        daemon.sent();
        assert_eq!(records(&daemon.state).len(), records_used, "{why}");
    };
    let withdraw = |classic: Vec<u8>, v6: Vec<u8>| Op::Update {
        peer: 0,
        update: Update {
            withdrawn: classic,
            withdrawn_v6: v6,
            ..Update::default()
        },
        attrs: PLAIN,
    };
    let [both_v4, v4_and_v6] = mixed(0);
    expect(&mut daemon, both_v4, 2, "one a next hop, for both tables");
    // 0 and 1 again, in another UPDATE, and IPv6 ones: the first UPDATE's
    // record for 0 and 1 goes, that for 2 and 3 stays.
    expect(&mut daemon, v4_and_v6, 3, "one replaced, one added");
    let rules = |rules| Op::Policy { peer: 0, rules };
    expect(
        &mut daemon,
        rules(Rules::Tag),
        6,
        "one more for each, tagged",
    );
    expect(&mut daemon, rules(Rules::AcceptAll), 3, "as received again");
    let mut changed = PLAIN;
    changed.med = Some(1);
    expect(
        &mut daemon,
        one(0, 0, changed),
        4,
        "one route of two replaced",
    );
    expect(&mut daemon, withdraw(vec![0], vec![]), 3, "the replacement");
    expect(&mut daemon, withdraw(vec![2], vec![]), 3, "3 still uses it");
    expect(&mut daemon, withdraw(vec![3], vec![]), 2, "its last route");
    expect(
        &mut daemon,
        Op::LoseUnclean { peer: 0 },
        2,
        "stale routes keep their records: staleness is not in them",
    );
    expect(
        &mut daemon,
        Op::RestartTimeEnds { peer: 0 },
        0,
        "deleted with the restart",
    );
}

/// ADR-113 gate 2: one record for a whole UPDATE, whatever its next hops, is
/// caught by the comparison, and so is a stored record that originated routes
/// do not share by the count.
#[test]
fn the_daemons_own_sharing_defects_are_caught() {
    use super::mutants::{Mutant, activate};
    let caught = |mutant, ops: &[Op]| {
        run(ops, None);
        let _on = activate(mutant);
        std::panic::catch_unwind(|| run(ops, None)).is_err()
    };
    assert!(caught(Mutant::OneRecordPerUpdate, &mixed(0)));
    let originate = Op::Originate {
        v6: false,
        prefixes: vec![0, 1],
        next_hop: 0,
        attrs: PLAIN,
    };
    assert!(caught(Mutant::OriginationNotInterned, &[originate]));
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    /// ADR-113 gate 1.
    #[test]
    fn the_tables_hold_and_send_what_a_route_object_each_did(
        ops in proptest::collection::vec(op(), 1..60)
    ) {
        run(&ops, None);
    }
}

/// One UPDATE that carries IPv4 routes in both encodings, and one with IPv4
/// and IPv6 routes, each group under its own next hop.
fn mixed(peer: usize) -> [Op; 2] {
    [true, false].map(|v4| Op::Update {
        peer,
        update: Update {
            classic: (vec![0, 1], 0),
            mp: Some((v4, vec![2, 3], 1)),
            ..Update::default()
        },
        attrs: PLAIN,
    })
}

fn one(peer: usize, prefix: u8, attrs: Attrs) -> Op {
    Op::Update {
        peer,
        update: Update {
            classic: (vec![prefix], 0),
            ..Update::default()
        },
        attrs,
    }
}

/// Routes announced together, then changed one at a time in each attribute,
/// then withdrawn one at a time: every other route stays as it was.
#[test]
fn routes_that_share_attributes_change_one_at_a_time() {
    let mut ops: Vec<Op> = (0..PEERS.len()).flat_map(mixed).collect();
    let changes: [fn(&mut Attrs); 8] = [
        |a| a.origin = Origin::Incomplete,
        |a| a.extra_hops = 2,
        |a| a.med = Some(1),
        |a| a.local_pref = Some(1),
        |a| a.community = 2,
        |a| a.large = true,
        |a| a.aggregate = true,
        |a| a.partial = true,
    ];
    for peer in [0, 2, 3] {
        for change in changes {
            let mut attrs = PLAIN;
            change(&mut attrs);
            ops.push(one(peer, 1, attrs));
            ops.push(one(peer, 1, PLAIN));
        }
        for prefix in 0..4 {
            ops.push(Op::Update {
                peer,
                update: Update {
                    withdrawn: vec![prefix],
                    withdrawn_v6: vec![prefix],
                    ..Update::default()
                },
                attrs: PLAIN,
            });
        }
    }
    run(&ops, None);
}

/// The comparison sees every way a shared record could go wrong: each defect
/// planted in the model makes it fail, on a sequence that passes without it.
#[test]
fn the_comparison_catches_each_planted_defect() {
    let lose_and_return = |peer| {
        [
            Op::LoseUnclean { peer },
            Op::Establish { peer },
            Op::EndOfRib { peer, v6: false },
        ]
    };
    let withdraw = |peer, prefix| Op::Update {
        peer,
        update: Update {
            withdrawn: vec![prefix],
            ..Update::default()
        },
        attrs: PLAIN,
    };
    let mut changed = PLAIN;
    changed.med = Some(1);
    let cases: [(Planted, Vec<Op>); 7] = [
        (Planted::OneNextHopPerUpdate, mixed(0).into()),
        (
            Planted::PolicyEditsShared,
            [
                vec![Op::Policy {
                    peer: 0,
                    rules: Rules::Tag,
                }],
                mixed(0).into(),
            ]
            .concat(),
        ),
        (
            Planted::CandidateLosesStaleness,
            [mixed(0).to_vec(), lose_and_return(0).into()].concat(),
        ),
        (
            Planted::StalenessReachesOthers,
            [
                mixed(0).to_vec(),
                mixed(1).to_vec(),
                lose_and_return(0).into(),
            ]
            .concat(),
        ),
        (
            Planted::WithdrawalTakesSharers,
            [mixed(0).to_vec(), vec![withdraw(0, 0)]].concat(),
        ),
        (
            Planted::ReplacementReachesSharers,
            [mixed(0).to_vec(), vec![one(0, 0, changed)]].concat(),
        ),
        (
            Planted::WithdrawalNotSent,
            [mixed(0).to_vec(), vec![withdraw(0, 0)]].concat(),
        ),
    ];
    for (planted, ops) in cases {
        run(&ops, None);
        let caught = std::panic::catch_unwind(|| run(&ops, Some(planted))).is_err();
        assert!(caught, "{planted:?} was not caught");
        assert!(
            random_ops()
                .any(|ops| { std::panic::catch_unwind(|| run(&ops, Some(planted))).is_err() }),
            "no random sequence reached {planted:?}"
        );
    }
}

/// Some of the sequences the property test draws, the same on every run.
fn random_ops() -> impl Iterator<Item = Vec<Op>> {
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let ops = proptest::collection::vec(op(), 1..60);
    std::iter::repeat_with(move || ops.new_tree(&mut runner).unwrap().current()).take(64)
}
