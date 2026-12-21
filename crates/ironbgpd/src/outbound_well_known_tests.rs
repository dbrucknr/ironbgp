//! Which routes the RFC 1997 well-known communities keep from a peer, and
//! which communities the peer is sent with them (issue #695), read from the
//! bytes sent.
//!
//! RFC 1997, "Well-known Communities":
//!
//! - NO_EXPORT: "All routes received carrying a communities attribute
//!   containing this value MUST NOT be advertised outside a BGP confederation
//!   boundary (a stand-alone autonomous system that is not part of a
//!   confederation should be considered a confederation itself)."
//! - NO_ADVERTISE: "All routes received carrying a communities attribute
//!   containing this value MUST NOT be advertised to other BGP peers."
//! - NO_EXPORT_SUBCONFED: "All routes received carrying a communities
//!   attribute containing this value MUST NOT be advertised to external BGP
//!   peers (this includes peers in other members autonomous systems inside a
//!   BGP confederation)."
//!
//! RFC 1997, "Operation": "A BGP speaker receiving a route that does not have
//! the COMMUNITIES path attribute may append this attribute to the route when
//! propagating it to its peers. A BGP speaker receiving a route with the
//! COMMUNITIES path attribute may modify this attribute according to the
//! local policy."
//!
//! RFC 7999 §3.2: "A BGP speaker receiving an announcement tagged with the
//! BLACKHOLE community SHOULD add the NO_ADVERTISE or NO_EXPORT community"
//! — the receiver adds it, so the originator's own announcement must reach it.
//!
//! RFC 8642 is about which communities a "set" directive removes; it does
//! not say when the restriction is judged. RFC 7606 §7.8 covers a malformed
//! COMMUNITIES attribute only.
//!
//! So ([`expected`]):
//!
//! - a route this speaker originated (`PeerType::Local`) is sent with the
//!   communities it carries: the restriction is on routes *received*;
//! - a received route carrying one of the three is judged on the communities
//!   it has in the Loc-RIB, before export policy: a policy that deletes the
//!   community does not lift the peer's restriction;
//! - a community export policy adds travels with the route to that peer, for
//!   the receiver to apply: it was not received with the route.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ironbgp_policy::{
    Accept, ActionSequence, AddCommunity, AnyCondition, DefaultAction, Policy, RemoveCommunity,
    SetCommunities, Term,
};
use ironbgp_rib::{
    AdjRibOut, LocRib, PeerId, Route, RouteBuilder, next_hop::NextHopTreatment,
    oracle::AlwaysReachable,
};
use ironbgp_session::message::{BgpMessage, MAX_LEN, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AsPath, Community, IpAddress, NextHop, Nlri, Origin, PeerType};

use super::{
    PrefixDecision, PrefixDecisionV6, pack_updates, pack_updates_v6, propagate_prefix,
    propagate_prefix_v6,
};
use crate::daemon::mutants::{Mutant, activate};

/// The type code of COMMUNITIES (RFC 1997, "COMMUNITIES attribute").
const ATTR_COMMUNITIES: u8 = 8;

/// Our Member-AS Number and the confederation's identifier: toward an
/// external peer the route leaves the confederation.
const LOCAL_AS: u32 = 65000;
const PUBLIC_AS: u32 = 64496;

const NO_EXPORT: Community = Community::NO_EXPORT;
const NO_ADVERTISE: Community = Community::NO_ADVERTISE;
const NO_EXPORT_SUBCONFED: Community = Community::NO_EXPORT_SUBCONFED;
const WELL_KNOWN: [Community; 3] = [NO_EXPORT, NO_ADVERTISE, NO_EXPORT_SUBCONFED];
/// An ordinary community, which restricts nothing.
const TAG: Community = Community::from_parts(64496, 666);

/// Every source a Loc-RIB route can have.
const SOURCES: [PeerType; 4] = [
    PeerType::Local,
    PeerType::External,
    PeerType::Internal,
    PeerType::ConfedMember,
];
const RECEIVED: [PeerType; 3] = [
    PeerType::External,
    PeerType::Internal,
    PeerType::ConfedMember,
];
const PEER_TYPES: [PeerType; 3] = [
    PeerType::External,
    PeerType::ConfedMember,
    PeerType::Internal,
];

/// What the peer's export policy does to the route's communities, before
/// accepting it.
#[derive(Debug, Clone, Copy)]
enum Edit {
    None,
    Add(Community),
    Remove(Community),
    /// "set" to the empty list (RFC 8642 §2): every community removed.
    Clear,
}

/// Every edit: none, adding or removing each well-known community, clearing.
fn edits() -> Vec<Edit> {
    let mut edits = vec![Edit::None, Edit::Clear];
    for c in WELL_KNOWN {
        edits.push(Edit::Add(c));
        edits.push(Edit::Remove(c));
    }
    edits
}

/// Whether RFC 1997 forbids advertising a *received* route carrying `c` to a
/// `peer_type` peer. Written from the clauses above, not from the code.
fn forbids(c: Community, peer_type: PeerType) -> bool {
    match c.as_u32() {
        // NO_ADVERTISE: "to other BGP peers", every one.
        0xFFFF_FF02 => true,
        // NO_EXPORT: "outside a BGP confederation boundary". A member peer is
        // inside it (RFC 5065 §2, "AS Confederation").
        0xFFFF_FF01 => peer_type == PeerType::External,
        // NO_EXPORT_SUBCONFED: "to external BGP peers (this includes peers in
        // other members autonomous systems inside a BGP confederation)".
        0xFFFF_FF03 => matches!(peer_type, PeerType::External | PeerType::ConfedMember),
        _ => false,
    }
}

/// The communities a `peer_type` peer is sent for a route from `source`
/// carrying `carried`, under `edit`; `None` if it is sent nothing.
fn expected(
    source: PeerType,
    carried: &[Community],
    edit: Edit,
    peer_type: PeerType,
) -> Option<Vec<String>> {
    if source != PeerType::Local && carried.iter().any(|&c| forbids(c, peer_type)) {
        return None;
    }
    // The edits as `ironbgp-policy` documents them: `AddCommunity` appends,
    // even a community already there; `RemoveCommunity` removes every copy.
    let mut out: Vec<u32> = carried.iter().map(|c| c.as_u32()).collect();
    match edit {
        Edit::None => {}
        Edit::Add(c) => out.push(c.as_u32()),
        Edit::Remove(c) => out.retain(|&v| v != c.as_u32()),
        Edit::Clear => out.clear(),
    }
    out.sort_unstable();
    Some(out.into_iter().map(written).collect())
}

fn policy<A: IpAddress + 'static>(edit: Edit) -> Policy<Route<A>>
where
    Route<A>: ironbgp_policy::BgpRoute,
{
    let mut policy = Policy::new(DefaultAction::Accept);
    let actions = match edit {
        Edit::None => return policy,
        Edit::Add(c) => ActionSequence::new().then(AddCommunity::new(c)),
        Edit::Remove(c) => ActionSequence::new().then(RemoveCommunity::new(c)),
        Edit::Clear => ActionSequence::new().then(SetCommunities::new(Vec::new())),
    };
    policy.add_term(Term::new(AnyCondition, actions.then(Accept)));
    policy
}

/// One Loc-RIB route: where it came from, and its communities.
type Spec = (PeerType, Vec<Community>);

/// Each source with no community, the ordinary one, and each well-known one
/// alone and beside the ordinary one.
fn specs(sources: &[PeerType]) -> Vec<Spec> {
    let mut carried: Vec<Vec<Community>> = vec![vec![], vec![TAG]];
    for c in WELL_KNOWN {
        carried.push(vec![c]);
        carried.push(vec![TAG, c]);
    }
    sources
        .iter()
        .flat_map(|&s| carried.iter().map(move |c| (s, c.clone())))
        .collect()
}

fn source_id() -> PeerId {
    PeerId::from(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)))
}

fn destination() -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3))
}

fn nlri_v4(i: usize) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::new(198, 51, 100, u8::try_from(i).unwrap()), 32).unwrap()
}

fn nlri_v6(i: usize) -> Nlri<Ipv6Addr> {
    let base = (0x2001_0db8u128 << 96) | (u128::try_from(i).unwrap() << 80);
    Nlri::new(Ipv6Addr::from(base), 48).unwrap()
}

fn route<A: IpAddress>(nlri: Nlri<A>, next_hop: NextHop, (source, carried): &Spec) -> Route<A> {
    let mut builder = RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
        .next_hop(next_hop)
        .peer_type(*source)
        // A reflected route needs its source's BGP Identifier (RFC 4456 §8).
        .peer_bgp_id(Ipv4Addr::new(192, 0, 2, 2));
    for &c in carried {
        builder = builder.community(c);
    }
    builder.build()
}

/// The COMMUNITIES of an encoded UPDATE, sorted; empty if it has none.
/// RFC 4271 §4.3: flags, type code, then a one-octet length, or two with
/// Extended Length (0x10). RFC 1997: optional transitive, four octets each.
fn communities_on_wire(update: &[u8]) -> Vec<String> {
    assert_eq!(update[18], 2, "not an UPDATE");
    let body = &update[19..];
    let withdrawn = usize::from(u16::from_be_bytes([body[0], body[1]]));
    let rest = &body[2 + withdrawn..];
    let attrs_len = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
    let mut block = &rest[2..2 + attrs_len];
    let mut found: Option<Vec<u32>> = None;
    while !block.is_empty() {
        let (len, header) = if block[0] & 0x10 != 0 {
            (usize::from(u16::from_be_bytes([block[2], block[3]])), 4)
        } else {
            (usize::from(block[2]), 3)
        };
        if block[1] == ATTR_COMMUNITIES {
            assert_eq!(block[0] & 0xc0, 0xc0, "COMMUNITIES flags {:#04x}", block[0]);
            assert_eq!(len % 4, 0, "COMMUNITIES length");
            let values = block[header..header + len]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|v| u32::from_be_bytes(*v))
                .collect();
            assert!(found.replace(values).is_none(), "two COMMUNITIES");
        }
        block = &block[header + len..];
    }
    let mut found: Vec<u32> = found.unwrap_or_default();
    found.sort_unstable();
    found.into_iter().map(written).collect()
}

/// A community as RFC 1997 writes it: two 16-bit halves, `high:low`.
fn written(c: u32) -> String {
    format!("{}:{}", c >> 16, c & 0xFFFF)
}

/// The communities each prefix is announced with in `updates`.
fn announced(updates: Vec<UpdateMessage>) -> BTreeMap<String, Vec<String>> {
    let mut sent = BTreeMap::new();
    for update in updates {
        assert!(update.withdrawn.is_empty(), "{update:?}");
        let mut prefixes: Vec<String> = update.announced.iter().map(ToString::to_string).collect();
        for attribute in &update.attributes {
            if let PathAttribute::MpReachNlri(mp) = attribute {
                prefixes.extend(mp.prefixes.iter().map(|prefix| match prefix {
                    Prefix::V4(nlri) => nlri.to_string(),
                    Prefix::V6(nlri) => nlri.to_string(),
                }));
            }
        }
        let communities = communities_on_wire(&BgpMessage::Update(update).encode());
        for prefix in prefixes {
            assert!(
                sent.insert(prefix.clone(), communities.clone()).is_none(),
                "{prefix} announced twice"
            );
        }
    }
    sent
}

/// The Adj-RIB-Out of a `peer_type` peer. An internal one is a reflector's
/// client, so that internal routes reach it too.
fn adj_rib_out<A: IpAddress>(peer_type: PeerType) -> AdjRibOut<A> {
    if peer_type == PeerType::Internal {
        AdjRibOut::new_reflecting(PeerId::from(destination()), peer_type, 1)
    } else {
        AdjRibOut::new(PeerId::from(destination()), peer_type)
    }
}

/// What a `peer_type` peer is sent for `specs`, one prefix each, through the
/// whole export path: [`propagate_prefix`] and the packer.
fn sent_v4(specs: &[Spec], edit: Edit, peer_type: PeerType) -> BTreeMap<String, Vec<String>> {
    let mut out = adj_rib_out(peer_type);
    let clients = HashSet::from([destination()]);
    let policy = policy(edit);
    let mut loc_rib = LocRib::new();
    let next_hop = NextHop::V4(Ipv4Addr::new(192, 0, 2, 2));
    let mut decisions = Vec::new();
    for (i, spec) in specs.iter().enumerate() {
        loc_rib.insert(
            source_id(),
            route(nlri_v4(i), next_hop, spec),
            &AlwaysReachable,
        );
        let decision = propagate_prefix(
            nlri_v4(i),
            &loc_rib,
            &mut out,
            &clients,
            &policy,
            peer_type,
            LOCAL_AS,
            PUBLIC_AS,
            &BTreeSet::new(),
            Some(Ipv4Addr::new(192, 0, 2, 1)),
            NextHopTreatment::from(false),
            false,
        );
        match decision {
            PrefixDecision::Announce(_) => decisions.push(decision),
            PrefixDecision::NoChange(_) => {}
            PrefixDecision::Withdraw(_) => panic!("nothing was sent before: {decision:?}"),
        }
    }
    let packed = pack_updates(destination(), decisions, MAX_LEN, peer_type, true, None);
    announced(packed.updates.into_iter().map(|u| u.message).collect())
}

/// [`sent_v4`] for IPv6 (MP_REACH_NLRI, RFC 4760).
fn sent_v6(specs: &[Spec], edit: Edit, peer_type: PeerType) -> BTreeMap<String, Vec<String>> {
    let mut out = adj_rib_out(peer_type);
    let clients = HashSet::from([destination()]);
    let policy = policy(edit);
    let mut loc_rib = LocRib::new();
    let next_hop = NextHop::V6("2001:db8:ffff::2".parse().unwrap());
    let mut decisions = Vec::new();
    for (i, spec) in specs.iter().enumerate() {
        loc_rib.insert(
            source_id(),
            route(nlri_v6(i), next_hop, spec),
            &AlwaysReachable,
        );
        let decision = propagate_prefix_v6(
            nlri_v6(i),
            &loc_rib,
            &mut out,
            &clients,
            &policy,
            peer_type,
            LOCAL_AS,
            PUBLIC_AS,
            &BTreeSet::new(),
            Some("2001:db8:ffff::1".parse().unwrap()),
            NextHopTreatment::from(false),
            false,
        );
        match decision {
            PrefixDecisionV6::Announce(_) => decisions.push(decision),
            PrefixDecisionV6::NoChange(_) => {}
            PrefixDecisionV6::Withdraw(_) => panic!("nothing was sent before: {decision:?}"),
        }
    }
    let packed = pack_updates_v6(destination(), decisions, MAX_LEN, peer_type, true, None);
    announced(packed.updates.into_iter().map(|u| u.message).collect())
}

/// Asserts, in both families, that `specs` reach a `peer_type` peer under
/// `edit` as [`expected`] says.
fn check(specs: &[Spec], edit: Edit, peer_type: PeerType) {
    let want = |nlri: &dyn Fn(usize) -> String| -> BTreeMap<String, Vec<String>> {
        specs
            .iter()
            .enumerate()
            .filter_map(|(i, (source, carried))| {
                expected(*source, carried, edit, peer_type).map(|c| (nlri(i), c))
            })
            .collect()
    };
    assert_eq!(
        sent_v4(specs, edit, peer_type),
        want(&|i| nlri_v4(i).to_string()),
        "IPv4 to {peer_type:?} under {edit:?}, routes {specs:?}"
    );
    assert_eq!(
        sent_v6(specs, edit, peer_type),
        want(&|i| nlri_v6(i).to_string()),
        "IPv6 to {peer_type:?} under {edit:?}, routes {specs:?}"
    );
}

/// The #695 regression: a route the controller originates with NO_EXPORT,
/// NO_ADVERTISE or NO_EXPORT_SUBCONFED is sent, with the community, to
/// external, member and internal peers alike. RFC 1997 restricts routes
/// "received carrying" one; this speaker received nothing.
#[test]
fn an_originated_route_is_sent_with_its_well_known_community() {
    for peer_type in PEER_TYPES {
        for c in WELL_KNOWN {
            check(
                &[(PeerType::Local, vec![c]), (PeerType::Local, vec![TAG, c])],
                Edit::None,
                peer_type,
            );
        }
    }
}

/// RFC 1997, "Operation": a speaker "may append" or "modify" communities
/// "when propagating" a route. One that export policy adds was not received
/// with the route, so it keeps nothing from the peer; it is sent, for the
/// peer to apply (#695).
#[test]
fn a_well_known_community_added_by_export_policy_is_sent() {
    let clean: Vec<Spec> = SOURCES
        .iter()
        .flat_map(|&s| [(s, vec![]), (s, vec![TAG])])
        .collect();
    for peer_type in PEER_TYPES {
        for c in WELL_KNOWN {
            check(&clean, Edit::Add(c), peer_type);
        }
    }
}

/// RFC 1997: a received route carrying NO_EXPORT, NO_ADVERTISE or
/// NO_EXPORT_SUBCONFED "MUST NOT be advertised" where each says. The route is
/// judged on what it carries in the Loc-RIB, before export policy, so a
/// policy that removes the community, or sets the list to empty, does not
/// lift the restriction (#695).
#[test]
fn a_received_well_known_community_keeps_the_route_in_whatever_policy_removes() {
    let tagged: Vec<Spec> = RECEIVED
        .iter()
        .flat_map(|&s| WELL_KNOWN.map(|c| (s, vec![TAG, c])))
        .collect();
    for peer_type in PEER_TYPES {
        for edit in [Edit::None, Edit::Clear]
            .into_iter()
            .chain(WELL_KNOWN.map(Edit::Remove))
        {
            check(&tagged, edit, peer_type);
        }
    }
}

/// RFC 1997: NO_EXPORT_SUBCONFED keeps a received route from "peers in other
/// members autonomous systems inside a BGP confederation", while NO_EXPORT,
/// "outside a BGP confederation boundary", does not (RFC 5065: a member peer
/// is inside the confederation). Toward an internal peer neither applies.
#[test]
fn a_received_no_export_subconfed_route_stays_out_of_other_member_ases() {
    let specs: Vec<Spec> = RECEIVED
        .iter()
        .flat_map(|&s| [(s, vec![NO_EXPORT_SUBCONFED]), (s, vec![NO_EXPORT])])
        .collect();
    let member = sent_v4(&specs, Edit::None, PeerType::ConfedMember);
    let internal = sent_v4(&specs, Edit::None, PeerType::Internal);
    for (i, (_, carried)) in specs.iter().enumerate() {
        let prefix = nlri_v4(i).to_string();
        assert_eq!(
            member.contains_key(&prefix),
            carried == &[NO_EXPORT],
            "to a member peer: {carried:?}"
        );
        assert!(
            internal.contains_key(&prefix),
            "to an internal peer: {carried:?}"
        );
    }
    check(&specs, Edit::None, PeerType::ConfedMember);
}

/// Every source, community and policy edit, to every kind of peer, in both
/// families, against [`expected`].
#[test]
fn every_combination_is_sent_as_rfc_1997_says() {
    let specs = specs(&SOURCES);
    for peer_type in PEER_TYPES {
        for edit in edits() {
            check(&specs, edit, peer_type);
        }
    }
}

/// One change to the Loc-RIB in [`a_change_in_eligibility_is_sent`].
enum Step {
    Insert(PeerId, Spec),
    Withdraw(PeerId),
}

/// When the selected route changes whether it may be sent, the peer is told:
/// a withdrawal when a received route gains a well-known community (RFC 4271
/// §9.1.3: a route no longer to be advertised is withdrawn), an announcement
/// when it loses it. A route the controller originates is selected over a
/// peer's (local policy, `best_path`), and is judged on its own source: it is
/// sent with NO_EXPORT while it is selected, and the peer's NO_ADVERTISE
/// route, once selected, is withdrawn.
#[test]
fn a_change_in_eligibility_is_sent() {
    let n = nlri_v4(1);
    let peer = source_id();
    let local = PeerId::from(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let next_hop = NextHop::V4(Ipv4Addr::new(192, 0, 2, 2));
    let policy = policy(Edit::None);
    let clients = HashSet::new();
    let mut loc_rib: LocRib<Ipv4Addr> = LocRib::new();
    let mut out = adj_rib_out(PeerType::External);
    // What the peer holds, from the decisions.
    let mut held: Option<Vec<String>> = None;

    let steps = [
        Step::Insert(peer, (PeerType::External, vec![TAG])),
        Step::Insert(peer, (PeerType::External, vec![TAG, NO_EXPORT])),
        Step::Insert(peer, (PeerType::External, vec![TAG])),
        Step::Insert(local, (PeerType::Local, vec![NO_EXPORT])),
        Step::Insert(peer, (PeerType::External, vec![NO_ADVERTISE])),
        Step::Withdraw(local),
        Step::Insert(local, (PeerType::Local, vec![NO_ADVERTISE])),
        Step::Insert(local, (PeerType::Local, vec![TAG])),
        Step::Withdraw(local),
        Step::Insert(peer, (PeerType::External, vec![NO_EXPORT_SUBCONFED])),
        Step::Insert(peer, (PeerType::External, vec![])),
    ];
    // The model: each source's route, and the selected one (ours first).
    let mut model: BTreeMap<bool, Spec> = BTreeMap::new();
    for (k, step) in steps.into_iter().enumerate() {
        match step {
            Step::Insert(from, spec) => {
                model.insert(from == local, spec.clone());
                loc_rib.insert(from, route(n, next_hop, &spec), &AlwaysReachable);
            }
            Step::Withdraw(from) => {
                model.remove(&(from == local));
                loc_rib.withdraw(&from, &n, &AlwaysReachable);
            }
        }
        let want = model.last_key_value().and_then(|(_, (source, carried))| {
            expected(*source, carried, Edit::None, PeerType::External)
        });
        let decision = propagate_prefix(
            n,
            &loc_rib,
            &mut out,
            &clients,
            &policy,
            PeerType::External,
            LOCAL_AS,
            PUBLIC_AS,
            &BTreeSet::new(),
            Some(Ipv4Addr::new(192, 0, 2, 1)),
            NextHopTreatment::from(false),
            false,
        );
        match (&held, &want, &decision) {
            (_, Some(c), PrefixDecision::Announce(_)) if held.as_ref() != Some(c) => {
                let sent = sent_one(decision.clone());
                assert_eq!(&sent, c, "step {k}: announced with the wrong communities");
            }
            (Some(_), None, PrefixDecision::Withdraw(_)) => {}
            (h, w, PrefixDecision::NoChange(_)) if h == w => {}
            _ => panic!("step {k}: held {held:?}, want {want:?}, got {decision:?}"),
        }
        held = want;
    }
}

/// The communities `decision`, an announcement, puts on the wire.
fn sent_one(decision: PrefixDecision) -> Vec<String> {
    let packed = pack_updates(
        destination(),
        vec![decision],
        MAX_LEN,
        PeerType::External,
        true,
        None,
    );
    let sent = announced(packed.updates.into_iter().map(|u| u.message).collect());
    sent.into_values().next().expect("one announcement")
}

// ── Negative controls (#281) ────────────────────────────────────────────────

/// With the check after export policy applied to originated routes too, as
/// before #695, an originated NO_EXPORT route is not sent to an external
/// peer.
#[test]
#[should_panic(expected = "IPv4 to External")]
fn control_originated_suppressed_after_policy() {
    let _mutant = activate(Mutant::OriginatedWellKnownSuppressed);
    an_originated_route_is_sent_with_its_well_known_community();
}

/// The same mutant, seen by the eligibility sequence.
#[test]
#[should_panic(expected = "step 3")]
fn control_originated_suppressed_after_policy_sequence() {
    let _mutant = activate(Mutant::OriginatedWellKnownSuppressed);
    a_change_in_eligibility_is_sent();
}

/// With received routes judged on what export policy leaves, as before #695,
/// a policy that removes NO_EXPORT lets the route out.
#[test]
#[should_panic(expected = "IPv4 to External")]
fn control_received_judged_after_policy_removal() {
    let _mutant = activate(Mutant::WellKnownJudgedAfterPolicy);
    a_received_well_known_community_keeps_the_route_in_whatever_policy_removes();
}

/// The same mutant: a community export policy adds keeps the route back.
#[test]
#[should_panic(expected = "IPv4 to External")]
fn control_received_judged_after_policy_addition() {
    let _mutant = activate(Mutant::WellKnownJudgedAfterPolicy);
    a_well_known_community_added_by_export_policy_is_sent();
}
