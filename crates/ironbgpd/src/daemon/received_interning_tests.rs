// daemon/received_interning_tests.rs — received routes with equal rare
// attributes share one allocation across UPDATEs and peers (ADR-104), and
// that sharing changes nothing the daemon selects, stores or sends.
//
// The main evidence is a differential test: two daemons, one with the
// interner and one without it (`Mutant::ReceivedNotInterned`, the code as it
// was: one set per UPDATE), are fed the same random sequence of
// announcements, withdrawals, session losses with and without Graceful
// Restart (RFC 4724 §4.2 stale marking), re-establishment, End-of-RIB (the
// stale sweep) and import-policy re-evaluation, with one peer's import policy
// and another's export policy rewriting communities. After every step both
// must hold the same Adj-RIBs-In, the same Loc-RIB candidates and best routes,
// attribute values included, and must have queued the same UPDATEs to every
// peer. Comparing against the old code, not a model, is the point: interning
// changes storage only, so the old behaviour is the oracle.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use ironbgp_policy::action::{ActionSequence, AddCommunity};
use ironbgp_policy::condition::AnyCondition;
use ironbgp_policy::term::PolicyBuilder;
use ironbgp_policy::{Accept, DefaultAction};
use ironbgp_rib::{Route, RouteRef};
use ironbgp_session::message::{
    Capability, GracefulRestartFamily, MpReachNlri, MpUnreachNlri, PathAttribute, Prefix,
    UpdateMessage,
};
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{
    AfiSafi, AsPath, AsPathSegment, Asn, Community, LargeCommunity, NextHop, Nlri, Origin, PeerType,
};
use proptest::prelude::*;

use super::DaemonState;
use super::last_feasible_tests::{FixedOracle, Receivers};
use super::mutants::{Mutant, activate};

const LOCAL_AS: u32 = 64512;
/// A and B negotiate Graceful Restart; C does not.
const PEERS: [(Ipv4Addr, u32, bool); 3] = [
    (Ipv4Addr::new(192, 0, 2, 2), 64601, true),
    (Ipv4Addr::new(192, 0, 2, 3), 64602, true),
    (Ipv4Addr::new(192, 0, 2, 4), 64603, false),
];
/// Peer C's import policy adds this community to every route it accepts.
const IMPORT_TAG: u32 = Community::from_parts(64512, 77).as_u32();
/// Peer B's export policy adds this one to every route it is sent.
const EXPORT_TAG: u32 = Community::from_parts(64512, 88).as_u32();

fn ip(i: usize) -> IpAddr {
    IpAddr::V4(PEERS[i].0)
}

fn v4_prefix(i: u8) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::new(198, 51, 100, i * 32), 27).unwrap()
}

fn v6_prefix(i: u8) -> Nlri<Ipv6Addr> {
    Nlri::new(
        Ipv6Addr::new(0x2001, 0xdb8, u16::from(i), 0, 0, 0, 0, 0),
        48,
    )
    .unwrap()
}

const V4_PREFIXES: u8 = 4;
const V6_PREFIXES: u8 = 2;

fn caps(gr: bool) -> Vec<Capability> {
    let mut caps = vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    if gr {
        caps.push(Capability::GracefulRestart {
            restart_flags: 0,
            restart_time: 120,
            families: [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST]
                .into_iter()
                .map(|afi_safi| GracefulRestartFamily {
                    afi_safi,
                    forwarding_preserved: true,
                })
                .collect(),
        });
    }
    caps
}

fn establish(state: &mut DaemonState, i: usize) {
    let (addr, asn, gr) = PEERS[i];
    state.on_established(
        IpAddr::V4(addr),
        addr,
        PeerType::External,
        asn,
        90,
        &caps(gr),
        None,
    );
}

fn tag<R: ironbgp_policy::BgpRoute + 'static>(c: u32) -> ActionSequence<R> {
    ActionSequence::new()
        .then(AddCommunity::new(Community::from(c)))
        .then(Accept)
}

fn daemon() -> (DaemonState, Receivers) {
    let peers: Vec<_> = PEERS
        .iter()
        .map(|&(a, asn, _)| (IpAddr::V4(a), asn))
        .collect();
    let (mut state, receivers) = crate::daemon::tests::make_state(LOCAL_AS, &peers);
    state.set_oracles(FixedOracle, FixedOracle);
    Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8:ffff::1".parse().unwrap());
    state.import_policies.insert(
        ip(2),
        PolicyBuilder::new(DefaultAction::Accept)
            .term(AnyCondition, tag(IMPORT_TAG))
            .build(),
    );
    state.import_policies_v6.insert(
        ip(2),
        PolicyBuilder::new(DefaultAction::Accept)
            .term(AnyCondition, tag(IMPORT_TAG))
            .build(),
    );
    state.export_policies.insert(
        ip(1),
        PolicyBuilder::new(DefaultAction::Accept)
            .term(AnyCondition, tag(EXPORT_TAG))
            .build(),
    );
    for i in 0..PEERS.len() {
        establish(&mut state, i);
    }
    (state, receivers)
}

/// The rare attributes an announcement carries: few distinct values, so
/// routes from different UPDATEs and peers often share one.
#[derive(Debug, Clone, Copy)]
struct Rare {
    community: u8,
    large: bool,
}

fn rare_attributes(rare: Rare) -> Vec<PathAttribute> {
    let mut attrs = Vec::new();
    if rare.community > 0 {
        attrs.push(PathAttribute::Communities(vec![Community::from(
            (LOCAL_AS << 16) | u32::from(rare.community),
        )]));
    }
    if rare.large {
        attrs.push(PathAttribute::LargeCommunities(
            vec![LargeCommunity::new(LOCAL_AS, 1, 2)].into(),
        ));
    }
    attrs
}

fn path(peer: usize, extra: u8) -> PathAttribute {
    let mut asns = vec![Asn::new(PEERS[peer].1)];
    asns.extend((0..extra).map(|k| Asn::new(64700 + u32::from(k))));
    PathAttribute::AsPath(AsPath::from_segments(vec![AsPathSegment::Sequence(asns)]))
}

fn announce_v4(peer: usize, prefixes: &[u8], extra: u8, rare: Rare) -> UpdateMessage {
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        path(peer, extra),
        PathAttribute::NextHop(PEERS[peer].0),
    ];
    attributes.extend(rare_attributes(rare));
    UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced: prefixes.iter().map(|&p| v4_prefix(p)).collect(),
    }
}

fn announce_v6(peer: usize, prefixes: &[u8], extra: u8, rare: Rare) -> UpdateMessage {
    let next_hop = Ipv6Addr::new(
        0x2001,
        0xdb8,
        0xee,
        0,
        0,
        0,
        0,
        2 + u16::try_from(peer).unwrap(),
    );
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        path(peer, extra),
        PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            next_hop: NextHop::V6(next_hop),
            prefixes: prefixes.iter().map(|&p| Prefix::V6(v6_prefix(p))).collect(),
        }),
    ];
    attributes.extend(rare_attributes(rare));
    UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced: vec![],
    }
}

fn withdraw_v4(prefixes: &[u8]) -> UpdateMessage {
    UpdateMessage {
        withdrawn: prefixes.iter().map(|&p| v4_prefix(p)).collect(),
        attributes: vec![],
        announced: vec![],
    }
}

fn withdraw_v6(prefixes: &[u8]) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            prefixes: prefixes.iter().map(|&p| Prefix::V6(v6_prefix(p))).collect(),
        })],
        announced: vec![],
    }
}

/// RFC 4724 §2: an UPDATE with nothing in it is the IPv4 End-of-RIB, and an
/// MP_UNREACH_NLRI with no prefixes the IPv6 one.
fn end_of_rib() -> [UpdateMessage; 2] {
    [withdraw_v4(&[]), withdraw_v6(&[])]
}

#[derive(Debug, Clone)]
enum Op {
    AnnounceV4 {
        peer: usize,
        prefixes: Vec<u8>,
        extra: u8,
        rare: Rare,
    },
    AnnounceV6 {
        peer: usize,
        prefixes: Vec<u8>,
        extra: u8,
        rare: Rare,
    },
    WithdrawV4 {
        peer: usize,
        prefixes: Vec<u8>,
    },
    WithdrawV6 {
        peer: usize,
        prefixes: Vec<u8>,
    },
    /// Graceful Restart applies to A and B: their routes are kept, stale.
    LoseUnclean {
        peer: usize,
    },
    /// Routes deleted at once (RFC 4271 §8.2.2).
    LoseOperator {
        peer: usize,
    },
    Establish {
        peer: usize,
    },
    EndOfRib {
        peer: usize,
    },
    /// Import policy re-run over the peer's Adj-RIB-In (soft reconfiguration).
    Reimport {
        peer: usize,
        accept: bool,
    },
}

fn rare() -> impl Strategy<Value = Rare> {
    (0u8..4, any::<bool>()).prop_map(|(community, large)| Rare { community, large })
}

fn op() -> impl Strategy<Value = Op> {
    let peer = 0..PEERS.len();
    let v4 = proptest::collection::vec(0..V4_PREFIXES, 1..=3);
    let v6 = proptest::collection::vec(0..V6_PREFIXES, 1..=2);
    prop_oneof![
        4 => (peer.clone(), v4.clone(), 0u8..3, rare())
            .prop_map(|(peer, prefixes, extra, rare)| Op::AnnounceV4 { peer, prefixes, extra, rare }),
        2 => (peer.clone(), v6.clone(), 0u8..3, rare())
            .prop_map(|(peer, prefixes, extra, rare)| Op::AnnounceV6 { peer, prefixes, extra, rare }),
        2 => (peer.clone(), v4).prop_map(|(peer, prefixes)| Op::WithdrawV4 { peer, prefixes }),
        1 => (peer.clone(), v6).prop_map(|(peer, prefixes)| Op::WithdrawV6 { peer, prefixes }),
        1 => peer.clone().prop_map(|peer| Op::LoseUnclean { peer }),
        1 => peer.clone().prop_map(|peer| Op::LoseOperator { peer }),
        2 => peer.clone().prop_map(|peer| Op::Establish { peer }),
        1 => peer.clone().prop_map(|peer| Op::EndOfRib { peer }),
        1 => (peer, any::<bool>()).prop_map(|(peer, accept)| Op::Reimport { peer, accept }),
    ]
}

/// One daemon under test, and which of its sessions are up.
struct World {
    state: DaemonState,
    receivers: Receivers,
    up: [bool; 3],
    /// The defect this daemon runs with, if any: the old code
    /// (`ReceivedNotInterned`), or a negative control's.
    mutant: Option<Mutant>,
}

impl World {
    fn new(interned: bool) -> Self {
        Self::with_mutant((!interned).then_some(Mutant::ReceivedNotInterned))
    }

    fn with_mutant(mutant: Option<Mutant>) -> Self {
        let (state, receivers) = daemon();
        let mut world = Self {
            state,
            receivers,
            up: [true; 3],
            mutant,
        };
        world.sent();
        world
    }

    /// Runs `f` with interning switched off for the old-code daemon.
    fn with<T>(&mut self, f: impl FnOnce(&mut DaemonState) -> T) -> T {
        let _defect = self.mutant.map(activate);
        f(&mut self.state)
    }

    fn update(&mut self, peer: usize, msg: UpdateMessage) {
        if self.up[peer] {
            self.with(|s| s.on_route_update(ip(peer), msg));
        }
    }

    fn apply(&mut self, op: &Op) {
        match op.clone() {
            Op::AnnounceV4 {
                peer,
                prefixes,
                extra,
                rare,
            } => {
                self.update(peer, announce_v4(peer, &prefixes, extra, rare));
            }
            Op::AnnounceV6 {
                peer,
                prefixes,
                extra,
                rare,
            } => {
                self.update(peer, announce_v6(peer, &prefixes, extra, rare));
            }
            Op::WithdrawV4 { peer, prefixes } => self.update(peer, withdraw_v4(&prefixes)),
            Op::WithdrawV6 { peer, prefixes } => self.update(peer, withdraw_v6(&prefixes)),
            Op::LoseUnclean { peer } | Op::LoseOperator { peer } if self.up[peer] => {
                let reason = if matches!(op, Op::LoseUnclean { .. }) {
                    TerminationReason::Unclean
                } else {
                    TerminationReason::OperatorStop
                };
                self.with(|s| s.on_terminated(ip(peer), reason, true));
                self.up[peer] = false;
            }
            Op::Establish { peer } if !self.up[peer] => {
                self.with(|s| establish(s, peer));
                self.up[peer] = true;
            }
            Op::EndOfRib { peer } => {
                for msg in end_of_rib() {
                    self.update(peer, msg);
                }
            }
            Op::Reimport { peer, accept } => {
                let action = if accept {
                    DefaultAction::Accept
                } else {
                    DefaultAction::Reject
                };
                self.with(|s| s.set_import_default(ip(peer), action));
            }
            Op::LoseUnclean { .. } | Op::LoseOperator { .. } | Op::Establish { .. } => {}
        }
    }

    /// What each peer was sent since the last call: per peer and prefix,
    /// the announcements (with their attributes) and withdrawals in the
    /// order sent, and the End-of-RIBs. How prefixes are packed into
    /// UPDATEs, and the order of prefixes in one, or of UPDATEs for
    /// different prefixes, come from hash-table iteration, which differs
    /// between two daemons (and two runs of one) and means nothing to the
    /// peer (RFC 4271 §4.3, §9.2): only the order per prefix is kept.
    fn sent(&mut self) -> Sent {
        self.state.flush_pending();
        let mut sent = Sent::new();
        for (peer, rx) in &mut self.receivers {
            while let Ok(msg) = rx.try_recv() {
                record(&mut sent, *peer, &msg);
            }
        }
        sent
    }
}

type Sent = BTreeMap<(IpAddr, String), Vec<String>>;

fn record(sent: &mut Sent, peer: IpAddr, msg: &UpdateMessage) {
    let mut push = |prefix: String, event: String| {
        sent.entry((peer, prefix)).or_default().push(event);
    };
    let mut attrs: Vec<String> = Vec::new();
    let mut v6_reach: Vec<String> = Vec::new();
    let mut v6_unreach: Option<Vec<String>> = None;
    for attr in &msg.attributes {
        match attr {
            PathAttribute::MpReachNlri(MpReachNlri {
                next_hop, prefixes, ..
            }) => {
                attrs.push(format!("mp next hop {next_hop:?}"));
                v6_reach.extend(prefixes.iter().map(|p| format!("{p:?}")));
            }
            PathAttribute::MpUnreachNlri(MpUnreachNlri { prefixes, .. }) => {
                v6_unreach = Some(prefixes.iter().map(|p| format!("{p:?}")).collect());
            }
            other => attrs.push(format!("{other:?}")),
        }
    }
    let attrs = attrs.join(" ");
    if msg.withdrawn.is_empty() && msg.announced.is_empty() && msg.attributes.is_empty() {
        push("End-of-RIB IPv4".into(), String::new());
    }
    if v6_unreach.as_ref().is_some_and(Vec::is_empty) && msg.attributes.len() == 1 {
        push("End-of-RIB IPv6".into(), String::new());
    }
    for n in &msg.withdrawn {
        push(n.to_string(), "withdrawn".into());
    }
    for p in v6_unreach.into_iter().flatten() {
        push(p, "withdrawn".into());
    }
    for n in &msg.announced {
        push(n.to_string(), attrs.clone());
    }
    for p in v6_reach {
        push(p, attrs.clone());
    }
}

type Held<A> = BTreeMap<String, Vec<(IpAddr, Route<A>)>>;

/// Every Loc-RIB candidate, by prefix and peer, best first.
fn loc_rib<A: ironbgp_types::IpAddress>(
    rib: &ironbgp_rib::LocRib<A>,
    prefixes: impl Iterator<Item = Nlri<A>>,
) -> Held<A> {
    prefixes
        .filter_map(|nlri| {
            let best = rib.best(&nlri).map(RouteRef::to_route);
            let mut held: Vec<_> = rib
                .candidates(&nlri)?
                .into_iter()
                .map(|(peer, route)| (peer.ip(), route.to_route()))
                .collect();
            held.sort_by_key(|(peer, _)| *peer);
            if let Some(best) = best {
                held.insert(0, (IpAddr::V4(Ipv4Addr::UNSPECIFIED), best));
            }
            Some((nlri.to_string(), held))
        })
        .collect()
}

fn adj_ribs_in(state: &DaemonState) -> Vec<String> {
    let mut held: Vec<String> =
        state
            .adj_ribs_in
            .iter()
            .flat_map(|(peer, rib)| rib.routes().map(move |(n, r)| format!("{peer} {n} {r:?}")))
            .chain(state.adj_ribs_in_v6.iter().flat_map(|(peer, rib)| {
                rib.routes().map(move |(n, r)| format!("{peer} {n} {r:?}"))
            }))
            .collect();
    held.sort();
    held
}

fn assert_same(new: &mut World, old: &mut World, step: &str) {
    let v4 = || (0..V4_PREFIXES).map(v4_prefix);
    let v6 = || (0..V6_PREFIXES).map(v6_prefix);
    assert_eq!(
        loc_rib(&new.state.rib.loc_rib, v4()),
        loc_rib(&old.state.rib.loc_rib, v4()),
        "{step}: IPv4 Loc-RIB"
    );
    assert_eq!(
        loc_rib(&new.state.rib.loc_rib_v6, v6()),
        loc_rib(&old.state.rib.loc_rib_v6, v6()),
        "{step}: IPv6 Loc-RIB"
    );
    assert_eq!(
        adj_ribs_in(&new.state),
        adj_ribs_in(&old.state),
        "{step}: Adj-RIBs-In"
    );
    assert_eq!(new.sent(), old.sent(), "{step}: UPDATEs sent");
}

/// The interner holds at most one entry per distinct live value, and the
/// sharing it promises: equal values held by different routes are one
/// allocation.
fn assert_shared(world: &World) {
    let mut seen: Vec<Arc<ironbgp_rib::RareAttrs>> = Vec::new();
    let routes_v4 = world
        .state
        .adj_ribs_in
        .values()
        .flat_map(|r| r.routes().map(|(_, r)| r.rare.clone()));
    let routes_v6 = world
        .state
        .adj_ribs_in_v6
        .values()
        .flat_map(|r| r.routes().map(|(_, r)| r.rare.clone()));
    for rare in routes_v4.chain(routes_v6).flatten() {
        if let Some(other) = seen.iter().find(|s| ***s == *rare) {
            assert!(
                Arc::ptr_eq(other, &rare),
                "equal received sets not shared: {rare:?}"
            );
        } else {
            seen.push(rare);
        }
    }
}

/// Brings every session up, sends every End-of-RIB and withdraws everything.
fn wind_down(world: &mut World) {
    for peer in 0..PEERS.len() {
        world.apply(&Op::Establish { peer });
        world.apply(&Op::EndOfRib { peer });
        world.apply(&Op::WithdrawV4 {
            peer,
            prefixes: (0..V4_PREFIXES).collect(),
        });
        world.apply(&Op::WithdrawV6 {
            peer,
            prefixes: (0..V6_PREFIXES).collect(),
        });
    }
}

/// The outbound work done, then a heartbeat with no work and a settle
/// pass: what the event loop's pump and `on_heartbeat` do.
fn quiesce(world: &mut World) {
    world.sent();
    for _ in 0..=ironbgp_rib::SETTLE_TICKS {
        if world.state.received_attrs.settle_due() {
            world.state.settle_received_attrs();
        }
    }
}

fn run(ops: &[Op]) {
    run_against(ops, None);
}

/// [`run`], with the interning daemon running `defect`.
fn run_against(ops: &[Op], defect: Option<Mutant>) {
    let _clock = super::route::received_clock::set(Arc::new(|| 1_000));
    let mut new = World::with_mutant(defect);
    let mut old = World::new(false);
    assert_same(&mut new, &mut old, "setup");
    for (i, op) in ops.iter().enumerate() {
        new.apply(op);
        old.apply(op);
        assert_same(&mut new, &mut old, &format!("step {i} {op:?}"));
        assert_shared(&new);
        // The `invariants` build's check, in every build here.
        new.state.check_received_attrs();
    }
    wind_down(&mut new);
    wind_down(&mut old);
    assert_same(&mut new, &mut old, "wind-down");
    quiesce(&mut new);
    assert!(
        new.state.received_attrs.is_empty(),
        "{} sets left once every route is gone",
        new.state.received_attrs.len()
    );
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    #[test]
    fn interning_received_routes_changes_nothing_selected_stored_or_sent(
        ops in proptest::collection::vec(op(), 1..40)
    ) {
        run(&ops);
    }
}

const SHARED: Rare = Rare {
    community: 1,
    large: true,
};

/// Two peers' UPDATEs with equal communities: one allocation between them.
/// Negative control: without the interner they hold two.
#[test]
fn equal_sets_from_two_peers_share_one_allocation() {
    for interned in [true, false] {
        let mut world = World::new(interned);
        world.apply(&Op::AnnounceV4 {
            peer: 0,
            prefixes: vec![0],
            extra: 0,
            rare: SHARED,
        });
        world.apply(&Op::AnnounceV6 {
            peer: 1,
            prefixes: vec![0],
            extra: 1,
            rare: SHARED,
        });
        let a = world.state.adj_ribs_in[&ip(0)]
            .get(&v4_prefix(0))
            .unwrap()
            .rare
            .clone()
            .unwrap();
        let b = world.state.adj_ribs_in_v6[&ip(1)]
            .get(&v6_prefix(0))
            .unwrap()
            .rare
            .clone()
            .unwrap();
        assert_eq!(*a, *b);
        assert_eq!(Arc::ptr_eq(&a, &b), interned, "interned: {interned}");
    }
}

/// Peer C's import policy adds a community to its copy (`Arc::make_mut`);
/// peer A's route, which shared the received set, keeps the value it was
/// sent, and so does the set A's next UPDATE is given.
#[test]
fn a_policy_rewrite_of_one_route_never_changes_another_sharing_its_set() {
    let mut world = World::new(true);
    world.apply(&Op::AnnounceV4 {
        peer: 0,
        prefixes: vec![0],
        extra: 2,
        rare: SHARED,
    });
    world.apply(&Op::AnnounceV4 {
        peer: 2,
        prefixes: vec![1],
        extra: 0,
        rare: SHARED,
    });
    let communities = |r: RouteRef<'_, Ipv4Addr>| r.rare_or_default().communities.clone();
    let sent = vec![Community::from((LOCAL_AS << 16) | 1)];
    let a = world.state.rib.loc_rib.best(&v4_prefix(0)).unwrap();
    assert_eq!(communities(a), sent);
    let c = world.state.rib.loc_rib.best(&v4_prefix(1)).unwrap();
    let mut tagged = sent.clone();
    tagged.push(Community::from(IMPORT_TAG));
    assert_eq!(
        communities(c),
        tagged,
        "precondition: C's import policy ran"
    );
    // The export policy toward B rewrote what B is sent, not what is stored.
    world.sent();
    world.apply(&Op::AnnounceV4 {
        peer: 0,
        prefixes: vec![2],
        extra: 0,
        rare: SHARED,
    });
    let later = world.state.adj_ribs_in[&ip(0)].get(&v4_prefix(2)).unwrap();
    assert_eq!(communities(later.view()), sent);
    let first = world.state.adj_ribs_in[&ip(0)].get(&v4_prefix(0)).unwrap();
    assert!(Arc::ptr_eq(
        later.rare.as_ref().unwrap(),
        first.rare.as_ref().unwrap()
    ));
    assert_eq!(
        communities(world.state.rib.loc_rib.best(&v4_prefix(0)).unwrap()),
        sent
    );
}

/// The interner returns to empty once every route is withdrawn by UPDATE,
/// and once a session's routes are deleted, by the heartbeat's settle after
/// the work stops.
#[test]
fn unused_sets_are_freed() {
    let mut world = World::new(true);
    for c in 1..4 {
        world.apply(&Op::AnnounceV4 {
            peer: 0,
            prefixes: vec![c],
            extra: 0,
            rare: Rare {
                community: c,
                large: false,
            },
        });
    }
    assert_eq!(world.state.received_attrs.len(), 3);
    world.apply(&Op::WithdrawV4 {
        peer: 0,
        prefixes: vec![1, 2, 3],
    });
    quiesce(&mut world);
    assert!(world.state.received_attrs.is_empty());

    world.apply(&Op::AnnounceV4 {
        peer: 2,
        prefixes: vec![0, 1],
        extra: 0,
        rare: SHARED,
    });
    assert_eq!(world.state.received_attrs.len(), 1);
    // Settled, and quiet for long enough that retries are far apart: the
    // session's end must count as work, so the set is freed by the settle
    // pass that follows, not by a retry up to 64 heartbeats later.
    quiesce(&mut world);
    for _ in 0..200 {
        if world.state.received_attrs.settle_due() {
            world.state.settle_received_attrs();
        }
    }
    assert_eq!(world.state.received_attrs.len(), 1, "still in use");
    world.apply(&Op::LoseOperator { peer: 2 });
    quiesce(&mut world);
    assert!(
        world.state.received_attrs.is_empty(),
        "{}",
        world.state.received_attrs.len()
    );
}

/// Negative controls for the differential and the sharing check. An interner
/// that merges sets equal in communities but not in large communities (a
/// broken `Eq`) gives a later route another's attributes: the comparison with
/// the old code fails. With interning off, equal sets are not shared: the
/// sharing check fails.
#[test]
fn the_differential_fails_for_an_interner_that_merges_unequal_sets() {
    let ops = [
        Op::AnnounceV4 {
            peer: 0,
            prefixes: vec![0],
            extra: 0,
            rare: SHARED,
        },
        Op::AnnounceV4 {
            peer: 1,
            prefixes: vec![1],
            extra: 0,
            rare: Rare {
                community: 1,
                large: false,
            },
        },
    ];
    run(&ops);
    for defect in [
        Mutant::ReceivedInternIgnoresLarge,
        Mutant::ReceivedNotInterned,
    ] {
        let ops = ops.clone();
        let ops = [
            ops.as_slice(),
            &[Op::AnnounceV6 {
                peer: 2,
                prefixes: vec![0],
                extra: 0,
                rare: SHARED,
            }],
        ]
        .concat();
        let failed = std::panic::catch_unwind(|| run_against(&ops, Some(defect))).is_err();
        assert!(failed, "{defect:?} passed the differential");
    }
}

/// Negative control for the `invariants` check: routes whose sets were
/// never interned fail it.
#[test]
#[should_panic(expected = "invariant violated")]
fn the_invariant_check_fails_for_sets_that_were_not_interned() {
    let mut world = World::with_mutant(Some(Mutant::ReceivedNotInterned));
    world.apply(&Op::AnnounceV4 {
        peer: 0,
        prefixes: vec![0],
        extra: 0,
        rare: SHARED,
    });
    world.state.check_received_attrs();
}

/// The bounded check finds the same violation: some heartbeat's slice
/// reaches the route, here on the third peer's table. And it passes while
/// every set is interned.
#[test]
fn the_sliced_check_finds_a_set_that_was_not_interned() {
    let mut world = World::new(true);
    world.apply(&Op::AnnounceV4 {
        peer: 2,
        prefixes: vec![1],
        extra: 0,
        rare: SHARED,
    });
    for tick in 0..12 {
        world.state.check_received_slice(tick);
        world.state.check_invariants(tick);
    }
    let mut world = World::with_mutant(Some(Mutant::ReceivedNotInterned));
    world.apply(&Op::AnnounceV4 {
        peer: 2,
        prefixes: vec![1],
        extra: 0,
        rare: SHARED,
    });
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for tick in 1..12 {
            world.state.check_received_slice(tick);
        }
    }));
    assert!(caught.is_err(), "no slice reached the route");
}

/// The count rule of ADR-025 through the daemon (ADR-104 decision 3): above
/// 1,024 sets, an UPDATE naming at least as many routes as the interner kept
/// at its last sweep sweeps at its end, without waiting for a heartbeat. So
/// every route an UPDATE announces or withdraws, in either field, must be
/// counted. One peer, so no Adj-RIB-Out holds the sets.
#[test]
fn an_update_naming_as_many_routes_as_the_interner_holds_sweeps_it() {
    const N: u16 = 1_100;
    let prefixes: Vec<Nlri<Ipv4Addr>> = (0..N)
        .map(|i| {
            {
                let [hi, lo] = i.to_be_bytes();
                Nlri::new(Ipv4Addr::new(198, 18, hi, lo), 32)
            }
            .unwrap()
        })
        .collect();
    let fill = || {
        let (mut state, receivers) =
            crate::daemon::tests::make_state(LOCAL_AS, &[(ip(0), PEERS[0].1)]);
        state.set_oracles(FixedOracle, FixedOracle);
        establish(&mut state, 0);
        for (i, nlri) in prefixes.iter().enumerate() {
            let mut msg = announce_v4(
                0,
                &[],
                0,
                Rare {
                    community: 0,
                    large: false,
                },
            );
            msg.announced = vec![*nlri];
            msg.attributes
                .push(PathAttribute::Communities(vec![Community::from(
                    0xFC00_0000 | u32::try_from(i).unwrap(),
                )]));
            state.on_route_update(ip(0), msg);
        }
        state.received_attrs.sweep();
        assert_eq!(state.received_attrs.len(), usize::from(N));
        (state, receivers)
    };

    // Withdrawn in the WITHDRAWN ROUTES field.
    let (mut state, _r) = fill();
    state.on_route_update(
        ip(0),
        UpdateMessage {
            withdrawn: prefixes.clone(),
            attributes: vec![],
            announced: vec![],
        },
    );
    assert!(
        state.received_attrs.is_empty(),
        "{} left",
        state.received_attrs.len()
    );

    // Replaced by one announcement without communities.
    let (mut state, _r) = fill();
    let mut msg = announce_v4(
        0,
        &[],
        0,
        Rare {
            community: 0,
            large: false,
        },
    );
    msg.announced = prefixes.clone();
    state.on_route_update(ip(0), msg);
    assert!(
        state.received_attrs.is_empty(),
        "{} left",
        state.received_attrs.len()
    );
}

/// An Adj-RIB-Out that has not yet been sent a withdrawal still holds the
/// set it last sent; its letting go, when the peer is sent the change, is not
/// work the interner sees. The settle pass that follows the withdrawal keeps
/// the set, and a retry pass frees it once the change is sent (ADR-104
/// decision 4). The daemon's own Adj-RIBs-Out and interner, nothing mocked.
#[test]
fn a_set_an_adj_rib_out_holds_across_a_settle_is_freed_by_a_retry() {
    let mut world = World::new(true);
    world.apply(&Op::AnnounceV4 {
        peer: 0,
        prefixes: vec![0],
        extra: 0,
        rare: SHARED,
    });
    world.sent();
    world.apply(&Op::WithdrawV4 {
        peer: 0,
        prefixes: vec![0],
    });
    // The withdrawal is not sent yet: a whole settle pass keeps the set.
    let settle = |world: &mut World, ticks: u64| {
        for _ in 0..ticks {
            if world.state.received_attrs.settle_due() {
                world.state.settle_received_attrs();
            }
        }
    };
    settle(&mut world, ironbgp_rib::SETTLE_TICKS + 1);
    assert_eq!(
        world.state.received_attrs.len(),
        1,
        "held by the Adj-RIBs-Out the withdrawal has not reached"
    );
    // Sent: the Adj-RIBs-Out let go. No UPDATE follows, yet a retry frees it.
    world.sent();
    settle(
        &mut world,
        ironbgp_rib::SETTLE_RETRY_MAX + ironbgp_rib::SETTLE_TICKS,
    );
    assert!(
        world.state.received_attrs.is_empty(),
        "{} left",
        world.state.received_attrs.len()
    );
}
