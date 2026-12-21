//! Which MED each kind of peer is sent (issue #530), read from the bytes sent.
//!
//! RFC 4271 §5.1.4: "The MULTI_EXIT_DISC is an optional non-transitive
//! attribute that is intended to be used on external (inter-AS) links to
//! discriminate among multiple exit or entry points to the same neighboring
//! AS. ... If received over EBGP, the MULTI_EXIT_DISC attribute MAY be
//! propagated over IBGP to other BGP speakers within the same AS ... The
//! MULTI_EXIT_DISC attribute received from a neighboring AS MUST NOT be
//! propagated to other neighboring ASes."
//!
//! RFC 5065 §5.2: "It SHALL be legal for a BGP speaker to advertise an
//! unchanged NEXT_HOP and MULTI_EXIT_DISC (MED) attribute to peers in a
//! neighboring Member-AS of the local confederation."
//!
//! So, toward an external peer:
//!
//! - a route originated here carries the MED it was given: no neighbouring AS
//!   sent it;
//! - a route learned from an external peer carries none;
//! - a route learned from an internal or confederation-member peer carries
//!   none either. That router MAY have received the MED from another AS, and
//!   the UPDATE does not say, so only removing it satisfies the MUST NOT.
//!
//! Toward internal and member peers every route keeps its MED. A MED of 0 is
//! an attribute like any other: §9.1.2.2 (c) ranks a route without one the
//! same, but the two UPDATEs differ.
//!
//! The expected values come from those clauses ([`expected`]), and the MED is
//! read from the encoded UPDATE by a scanner of its own (RFC 4271 §4.3).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ironbgp_policy::{Accept, ActionSequence, AnyCondition, DefaultAction, Policy, SetMed, Term};
use ironbgp_rib::{
    AdjRibOut, LocRib, PeerId, Route, RouteBuilder, next_hop::NextHopTreatment,
    oracle::AlwaysReachable,
};
use ironbgp_session::message::{BgpMessage, MAX_LEN, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AsPath, IpAddress, Med, NextHop, Nlri, Origin, PeerType};
use proptest::prelude::*;

use super::{
    PrefixDecision, PrefixDecisionV6, pack_updates, pack_updates_v6, propagate_prefix,
    propagate_prefix_v6,
};
use crate::daemon::mutants::{Mutant, activate};

/// The type code of MULTI_EXIT_DISC (RFC 4271 §4.3 (d)).
const ATTR_MED: u8 = 4;

const LOCAL_AS: u32 = 64500;
const PUBLIC_AS: u32 = 64496;

/// Every source a Loc-RIB route can have.
const SOURCES: [PeerType; 4] = [
    PeerType::Local,
    PeerType::External,
    PeerType::Internal,
    PeerType::ConfedMember,
];
const PEER_TYPES: [PeerType; 3] = [
    PeerType::External,
    PeerType::ConfedMember,
    PeerType::Internal,
];

/// No MED, and the values at both ends of the four-octet range.
const MEDS: [Option<u32>; 5] = [None, Some(0), Some(1), Some(50), Some(u32::MAX)];

/// What the clauses above say `peer_type` is sent for a route from `source`
/// with `med`.
fn expected(source: PeerType, peer_type: PeerType, med: Option<u32>) -> Option<u32> {
    match (peer_type, source) {
        (PeerType::External, PeerType::Local) => med,
        (PeerType::External, _) => None,
        _ => med,
    }
}

/// One route of a batch: where it came from, and its MED.
type Spec = (PeerType, Option<u32>);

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

/// A route that differs from the others made here in its prefix, source and
/// MED only. Its AS_PATH is empty, as that of a route originated in our own
/// AS is whether this router or an internal peer originated it: an originated
/// and an internal route then go to an external peer with every other
/// attribute equal.
fn route<A: IpAddress>(nlri: Nlri<A>, next_hop: NextHop, (source, med): Spec) -> Route<A> {
    let mut builder = RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
        .next_hop(next_hop)
        .peer_type(source)
        // A reflected route needs its source's BGP Identifier (RFC 4456 §8).
        .peer_bgp_id(Ipv4Addr::new(192, 0, 2, 2));
    if let Some(med) = med {
        builder = builder.med(Med::new(med));
    }
    builder.build()
}

fn accept_all<A: IpAddress>() -> Policy<Route<A>> {
    Policy::new(DefaultAction::Accept)
}

fn setting<A: IpAddress + 'static>(action: SetMed) -> Policy<Route<A>>
where
    Route<A>: ironbgp_policy::BgpRoute,
{
    let mut policy = Policy::new(DefaultAction::Accept);
    policy.add_term(Term::new(
        AnyCondition,
        ActionSequence::new().then(action).then(Accept),
    ));
    policy
}

/// The MED of an encoded UPDATE, if it has one. RFC 4271 §4.3: flags, type
/// code, then a one-octet length, or two with Extended Length (0x10). MED is
/// optional and non-transitive (flags 0x80), and four octets.
fn med_on_wire(update: &[u8]) -> Option<u32> {
    assert_eq!(update[18], 2, "not an UPDATE");
    let body = &update[19..];
    let withdrawn = usize::from(u16::from_be_bytes([body[0], body[1]]));
    let rest = &body[2 + withdrawn..];
    let attrs_len = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
    let mut block = &rest[2..2 + attrs_len];
    let mut found = None;
    while !block.is_empty() {
        let (len, header) = if block[0] & 0x10 != 0 {
            (usize::from(u16::from_be_bytes([block[2], block[3]])), 4)
        } else {
            (usize::from(block[2]), 3)
        };
        if block[1] == ATTR_MED {
            assert_eq!(block[0] & 0xc0, 0x80, "MED flags {:#04x}", block[0]);
            assert_eq!(len, 4, "MED length");
            let v = &block[header..header + 4];
            let value = u32::from_be_bytes([v[0], v[1], v[2], v[3]]);
            assert!(found.replace(value).is_none(), "two MEDs in one UPDATE");
        }
        block = &block[header + len..];
    }
    found
}

/// The MED each prefix is announced with in `updates`.
fn meds(updates: Vec<UpdateMessage>) -> BTreeMap<String, Option<u32>> {
    let mut sent = BTreeMap::new();
    for update in updates {
        let mut prefixes: Vec<String> = update.announced.iter().map(ToString::to_string).collect();
        for attribute in &update.attributes {
            if let PathAttribute::MpReachNlri(mp) = attribute {
                prefixes.extend(mp.prefixes.iter().map(|prefix| match prefix {
                    Prefix::V4(nlri) => nlri.to_string(),
                    Prefix::V6(nlri) => nlri.to_string(),
                }));
            }
        }
        let med = med_on_wire(&BgpMessage::Update(update).encode());
        for prefix in prefixes {
            assert!(
                sent.insert(prefix.clone(), med).is_none(),
                "{prefix} announced twice"
            );
        }
    }
    sent
}

/// What a `peer_type` peer is sent for `specs`, one prefix each, in one batch
/// through the whole export path: [`propagate_prefix`] (outbound transforms,
/// export policy, Adj-RIB-Out) and the packer. The peer is a reflector's
/// client when it is internal, so that internal routes reach it too.
fn sent_v4(
    specs: &[Spec],
    policy: &Policy<Route<Ipv4Addr>>,
    peer_type: PeerType,
) -> BTreeMap<String, Option<u32>> {
    let mut out = if peer_type == PeerType::Internal {
        AdjRibOut::new_reflecting(PeerId::from(destination()), peer_type, 1)
    } else {
        AdjRibOut::new(PeerId::from(destination()), peer_type)
    };
    let clients = HashSet::from([destination()]);
    let mut loc_rib = LocRib::new();
    let next_hop = NextHop::V4(Ipv4Addr::new(192, 0, 2, 2));
    let mut decisions = Vec::new();
    for (i, &spec) in specs.iter().enumerate() {
        let route = route(nlri_v4(i), next_hop, spec);
        loc_rib.insert(source_id(), route, &AlwaysReachable);
        let decision = propagate_prefix(
            nlri_v4(i),
            &loc_rib,
            &mut out,
            &clients,
            policy,
            peer_type,
            LOCAL_AS,
            PUBLIC_AS,
            &BTreeSet::new(),
            Some(Ipv4Addr::new(192, 0, 2, 1)),
            NextHopTreatment::from(false),
            false,
        );
        assert!(
            matches!(decision, PrefixDecision::Announce(_)),
            "{decision:?}"
        );
        decisions.push(decision);
    }
    let packed = pack_updates(destination(), decisions, MAX_LEN, peer_type, true, None);
    meds(packed.updates.into_iter().map(|u| u.message).collect())
}

/// [`sent_v4`] for IPv6 (MP_REACH_NLRI, RFC 4760).
fn sent_v6(
    specs: &[Spec],
    policy: &Policy<Route<Ipv6Addr>>,
    peer_type: PeerType,
) -> BTreeMap<String, Option<u32>> {
    let mut out = if peer_type == PeerType::Internal {
        AdjRibOut::new_reflecting(PeerId::from(destination()), peer_type, 1)
    } else {
        AdjRibOut::new(PeerId::from(destination()), peer_type)
    };
    let clients = HashSet::from([destination()]);
    let mut loc_rib = LocRib::new();
    let next_hop = NextHop::V6("2001:db8:ffff::2".parse().unwrap());
    let mut decisions = Vec::new();
    for (i, &spec) in specs.iter().enumerate() {
        let route = route(nlri_v6(i), next_hop, spec);
        loc_rib.insert(source_id(), route, &AlwaysReachable);
        let decision = propagate_prefix_v6(
            nlri_v6(i),
            &loc_rib,
            &mut out,
            &clients,
            policy,
            peer_type,
            LOCAL_AS,
            PUBLIC_AS,
            &BTreeSet::new(),
            Some("2001:db8:ffff::1".parse().unwrap()),
            NextHopTreatment::from(false),
            false,
        );
        assert!(
            matches!(decision, PrefixDecisionV6::Announce(_)),
            "{decision:?}"
        );
        decisions.push(decision);
    }
    let packed = pack_updates_v6(destination(), decisions, MAX_LEN, peer_type, true, None);
    meds(packed.updates.into_iter().map(|u| u.message).collect())
}

/// Asserts, in both families, that `specs` reach a `peer_type` peer under the
/// given policies with the MEDs `want` gives.
fn check(
    specs: &[Spec],
    policies: (&Policy<Route<Ipv4Addr>>, &Policy<Route<Ipv6Addr>>),
    peer_type: PeerType,
    want: impl Fn(Spec) -> Option<u32>,
) {
    let want_v4: BTreeMap<_, _> = (0..)
        .zip(specs)
        .map(|(i, &spec)| (nlri_v4(i).to_string(), want(spec)))
        .collect();
    let want_v6: BTreeMap<_, _> = (0..)
        .zip(specs)
        .map(|(i, &spec)| (nlri_v6(i).to_string(), want(spec)))
        .collect();
    assert_eq!(
        sent_v4(specs, policies.0, peer_type),
        want_v4,
        "IPv4 to {peer_type:?}, routes {specs:?}"
    );
    assert_eq!(
        sent_v6(specs, policies.1, peer_type),
        want_v6,
        "IPv6 to {peer_type:?}, routes {specs:?}"
    );
}

/// [`check`] against the RFC's table, with no export policy.
fn check_unchanged_by_policy(specs: &[Spec], peer_type: PeerType) {
    check(
        specs,
        (&accept_all(), &accept_all()),
        peer_type,
        |(source, med)| expected(source, peer_type, med),
    );
}

/// The #530 regression: a MED set on a route originated here is sent to an
/// external peer, 0 included, and a route given none is sent without one.
#[test]
fn an_originated_med_is_sent_to_an_external_peer() {
    originated_med();
}

fn originated_med() {
    for med in MEDS {
        check(
            &[(PeerType::Local, med)],
            (&accept_all(), &accept_all()),
            PeerType::External,
            |_| med,
        );
    }
}

/// "MUST NOT be propagated to other neighboring ASes": a MED on a learned
/// route never reaches an external peer, even one an internal or member peer
/// sent, which that router may have received from another AS.
#[test]
fn a_learned_med_is_never_sent_to_an_external_peer() {
    learned_med();
}

fn learned_med() {
    for source in [
        PeerType::External,
        PeerType::Internal,
        PeerType::ConfedMember,
    ] {
        for med in MEDS {
            check(
                &[(source, med)],
                (&accept_all(), &accept_all()),
                PeerType::External,
                |_| None,
            );
        }
    }
}

/// Internal and confederation-member peers are sent every route's MED
/// unchanged, whatever its source (RFC 4271 §5.1.4, RFC 5065 §5.2).
#[test]
fn internal_and_member_peers_are_sent_every_med_unchanged() {
    for peer_type in [PeerType::Internal, PeerType::ConfedMember] {
        for source in SOURCES {
            for med in MEDS {
                check(
                    &[(source, med)],
                    (&accept_all(), &accept_all()),
                    peer_type,
                    |_| med,
                );
            }
        }
    }
}

/// An export policy's MED. On an originated route it is local whoever set it,
/// so an external peer is sent the policy's value, or none if the policy
/// clears it. On a learned route it cannot be told from a received one, so an
/// external peer is sent none (stricter than §5.1.4 asks). Internal and member
/// peers are sent what the policy left.
#[test]
fn a_med_set_by_export_policy_follows_the_routes_source() {
    policy_med();
}

fn policy_med() {
    for source in SOURCES {
        for peer_type in PEER_TYPES {
            for med in MEDS {
                check(
                    &[(source, med)],
                    (
                        &setting(SetMed::new(Med::new(70))),
                        &setting(SetMed::new(Med::new(70))),
                    ),
                    peer_type,
                    |_| expected(source, peer_type, Some(70)),
                );
                check(
                    &[(source, med)],
                    (&setting(SetMed::clear()), &setting(SetMed::clear())),
                    peer_type,
                    |_| None,
                );
            }
        }
    }
}

/// Routes alike in everything but source and MED, side by side in one batch:
/// each keeps its own MED, or lack of one. The packer groups routes by their
/// path attributes without looking at the source, so an internal route with
/// the MED of the originated one before it would join its UPDATE if the MED
/// were still on it.
#[test]
fn routes_in_one_batch_do_not_share_a_med() {
    one_batch();
}

fn one_batch() {
    let specs = [
        (PeerType::Local, Some(50)),
        (PeerType::Internal, Some(50)),
        (PeerType::Local, Some(50)),
        (PeerType::Local, Some(60)),
        (PeerType::Local, Some(0)),
        (PeerType::Local, None),
        (PeerType::Internal, Some(0)),
        (PeerType::External, Some(60)),
        (PeerType::Local, Some(60)),
        (PeerType::ConfedMember, None),
    ];
    for peer_type in PEER_TYPES {
        check_unchanged_by_policy(&specs, peer_type);
    }
}

/// The names of the checks that fail with `mutant` on.
fn caught_by(mutant: Mutant) -> Vec<&'static str> {
    let _on = activate(mutant);
    [
        ("originated_med", originated_med as fn()),
        ("learned_med", learned_med),
        ("policy_med", policy_med),
        ("one_batch", one_batch),
    ]
    .into_iter()
    .filter(|(_, check)| std::panic::catch_unwind(check).is_err())
    .map(|(name, _)| name)
    .collect()
}

/// Negative control: removing every MED toward an external peer, as before
/// #530, fails each check in which an originated route has one. The
/// received-MED check passes: that much was right.
#[test]
fn negative_control_removing_every_med_is_seen() {
    assert_eq!(
        caught_by(Mutant::EgressMedAlwaysRemoved),
        ["originated_med", "policy_med", "one_batch"]
    );
}

/// Negative control: keeping every MED fails each check in which a learned
/// route has one.
#[test]
fn negative_control_keeping_a_received_med_is_seen() {
    assert_eq!(
        caught_by(Mutant::EgressMedKept),
        ["learned_med", "policy_med", "one_batch"]
    );
}

fn spec_strategy() -> impl Strategy<Value = Spec> {
    let med = prop_oneof![
        // Few values, so that neighbours in a batch often share one.
        4 => proptest::option::of(0u32..3),
        1 => any::<u32>().prop_map(Some),
    ];
    (proptest::sample::select(SOURCES.to_vec()), med)
}

proptest! {
    /// Any batch of sources and MEDs, any peer type, both families: each
    /// prefix is announced once, with exactly the MED the RFC's table gives
    /// its route.
    #[test]
    fn every_route_is_sent_the_med_the_rfc_allows(
        specs in proptest::collection::vec(spec_strategy(), 1..24),
        peer_type in proptest::sample::select(PEER_TYPES.to_vec()),
    ) {
        check_unchanged_by_policy(&specs, peer_type);
    }
}
