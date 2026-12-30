// daemon/ipv4_afi_gate_tests.rs — issue #426: IPv4 routes and the IPv4
// End-of-RIB go only to a peer with which IPv4 unicast is negotiated.
//
// Expected behaviour, from the RFC text (rfc-editor.org), not from the code:
//
// - RFC 4760 §8: "To have a bi-directional exchange of routing information for
//   a particular <AFI, SAFI> between a pair of BGP speakers, each such speaker
//   MUST advertise to the other (via the Capability Advertisement mechanism)
//   the capability to support that particular <AFI, SAFI> route."
// - RFC 5492 §3: "a given capability can be used on a peering if that
//   capability has been advertised by both peers. If either peer has not
//   advertised it, the capability cannot be used."
// - RFC 4724 §3: routes are "explicitly associated with a particular AFI and
//   SAFI using the encoding of [BGP-MP] or implicitly associated with
//   <AFI=IPv4, SAFI=Unicast> if using the encoding of [BGP-4]". IPv4 routes in
//   the base UPDATE fields are therefore <1, 1>, and §8's MUST covers them.
// - RFC 4724 §2: "For the IPv4 unicast address family, the End-of-RIB marker
//   is an UPDATE message with the minimum length". It marks "the completion of
//   the initial routing update" of that family, so it is not sent for a family
//   that was not negotiated.
// - Neither clause is amended: RFC 7606 updates RFC 4760 for error handling
//   only, RFC 8538 updates RFC 4724 for NOTIFICATION handling only, and
//   RFC 8810 updates RFC 5492 to deprecate capability codes only.
// - A peer whose OPEN lists no Multiprotocol capability is a base BGP-4
//   speaker; IPv4 unicast is treated as negotiated with it (ADR-055).
//
// Every daemon here advertises <1, 1> and <2, 1> in its own OPEN
// (`build_local_capabilities`), so what the peer listed decides.
//
// Negative control: removing the `ipv4_capable_peers` checks (the code before
// #426) fails every test asserting that the IPv6-only peer is sent no IPv4;
// the positive controls (a dual-family peer, a peer without Multiprotocol)
// pass either way and show the channel and the route are there to be sent.

use std::net::{IpAddr, Ipv4Addr};

use ironbgp_rib::RouteBuilder;
use ironbgp_session::message::{Capability, GracefulRestartFamily, PathAttribute, UpdateMessage};
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{Afi, AfiSafi, AsPath, Asn, NextHop, Origin, PeerType};

use super::DaemonState;
use super::handle_session_terminated;
use super::last_feasible_tests::{
    AS_A, AS_B, AS_C, FixedOracle, LOCAL_AS, PEER_A, PEER_B, PEER_C, RESOLVABLE_V4, RESOLVABLE_V6,
    Receivers, announces_v4, announces_v6, drain, n4, n6, sent_to, withdraws_v4,
};
use super::tests::make_state;

fn mp(afi_safi: AfiSafi) -> Capability {
    Capability::MultiProtocol(afi_safi)
}

/// The OPEN of the issue's receiver: an `ipv6` channel only.
fn ipv6_only() -> Vec<Capability> {
    vec![mp(AfiSafi::IPV6_UNICAST)]
}

fn dual() -> Vec<Capability> {
    vec![mp(AfiSafi::IPV4_UNICAST), mp(AfiSafi::IPV6_UNICAST)]
}

/// Whether `m` is IPv4 unicast traffic: NLRI or withdrawn routes in the base
/// fields, the IPv4 End-of-RIB (RFC 4724 §2: the minimum-length UPDATE), or a
/// multiprotocol attribute for AFI 1.
fn is_ipv4(m: &UpdateMessage) -> bool {
    !m.announced.is_empty()
        || !m.withdrawn.is_empty()
        || m.attributes.is_empty()
        || m.attributes.iter().any(|a| match a {
            PathAttribute::MpReachNlri(r) => r.afi_safi.afi == Afi::IPV4,
            PathAttribute::MpUnreachNlri(u) => u.afi_safi.afi == Afi::IPV4,
            _ => false,
        })
}

fn is_ipv4_eor(m: &UpdateMessage) -> bool {
    m.announced.is_empty() && m.withdrawn.is_empty() && m.attributes.is_empty()
}

/// RFC 4724 §2: an UPDATE holding only an empty `MP_UNREACH_NLRI` for <2, 1>.
fn is_ipv6_eor(m: &UpdateMessage) -> bool {
    m.announced.is_empty()
        && m.withdrawn.is_empty()
        && matches!(m.attributes.as_slice(),
            [PathAttribute::MpUnreachNlri(u)] if u.afi_safi == AfiSafi::IPV6_UNICAST && u.prefixes.is_empty())
}

fn count(msgs: &[UpdateMessage], f: fn(&UpdateMessage) -> bool) -> usize {
    msgs.iter().filter(|m| f(m)).count()
}

/// Peers A, B, C and D configured (eBGP), none established yet.
fn daemon() -> (DaemonState, Receivers) {
    let (mut state, rx) = make_state(
        LOCAL_AS,
        &[
            (IpAddr::V4(PEER_A), AS_A),
            (IpAddr::V4(PEER_B), AS_B),
            (IpAddr::V4(PEER_C), AS_C),
            (IpAddr::V4(PEER_D), AS_D),
        ],
    );
    state.set_oracles(FixedOracle, FixedOracle);
    std::sync::Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::ff".parse().unwrap());
    (state, rx)
}

fn establish(state: &mut DaemonState, peer: Ipv4Addr, asn: u32, caps: &[Capability]) {
    state.on_established(
        IpAddr::V4(peer),
        peer,
        PeerType::External,
        asn,
        90,
        caps,
        None,
    );
}

fn originate_v4(state: &mut DaemonState) {
    state.originate_route(
        RouteBuilder::new(n4(), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V4(RESOLVABLE_V4))
            .peer_type(PeerType::Local)
            .build(),
    );
}

fn originate_v6(state: &mut DaemonState) {
    state.originate_route_v6(
        RouteBuilder::new(n6(), Origin::Igp, AsPath::new())
            .next_hop(NextHop::V6(RESOLVABLE_V6))
            .peer_type(PeerType::Local)
            .build(),
    );
}

/// The issue's case, initial update: B lists only <2, 1>. It is sent the
/// IPv6 table and the IPv6 End-of-RIB, and no IPv4 UPDATE at all — no route
/// and no 23-octet End-of-RIB — and nothing enters its IPv4 Adj-RIB-Out.
#[test]
fn ipv6_only_peer_is_sent_no_ipv4_table_and_no_ipv4_end_of_rib() {
    let (mut state, mut rx) = daemon();
    originate_v4(&mut state);
    originate_v6(&mut state);

    establish(&mut state, PEER_B, AS_B, &ipv6_only());

    let to_b = sent_to(&mut state, &mut rx, PEER_B);
    assert_eq!(
        count(&to_b, is_ipv4),
        0,
        "no IPv4 to an IPv6-only peer: {to_b:?}"
    );
    assert!(
        announces_v6(&to_b),
        "positive control: IPv6 table sent: {to_b:?}"
    );
    assert_eq!(count(&to_b, is_ipv6_eor), 1, "{to_b:?}");
    assert!(state.adj_ribs_out[&IpAddr::V4(PEER_B)].is_empty());
}

/// The issue's case, incremental change: an IPv4 route originated and then
/// withdrawn after B is up goes to C (both families), never to B.
#[test]
fn ipv6_only_peer_is_sent_no_incremental_ipv4_announcement_or_withdrawal() {
    let (mut state, mut rx) = daemon();
    establish(&mut state, PEER_B, AS_B, &ipv6_only());
    establish(&mut state, PEER_C, AS_C, &dual());
    drain(&mut state, &mut rx);

    originate_v4(&mut state);
    let to_b = sent_to(&mut state, &mut rx, PEER_B);
    let to_c = sent_to(&mut state, &mut rx, PEER_C);
    assert_eq!(count(&to_b, is_ipv4), 0, "{to_b:?}");
    assert!(announces_v4(&to_c), "positive control: {to_c:?}");

    state.withdraw_originated_route(n4());
    let to_b = sent_to(&mut state, &mut rx, PEER_B);
    let to_c = sent_to(&mut state, &mut rx, PEER_C);
    assert_eq!(count(&to_b, is_ipv4), 0, "{to_b:?}");
    assert!(withdraws_v4(&to_c), "positive control: {to_c:?}");

    // IPv6 still flows to B.
    originate_v6(&mut state);
    assert!(announces_v6(&sent_to(&mut state, &mut rx, PEER_B)));
}

/// ADR-055: an OPEN with no Multiprotocol capability — no capabilities at all,
/// or only others — is a base BGP-4 speaker's; IPv4 unicast is its family.
/// It is sent the IPv4 table and the IPv4 End-of-RIB, and no IPv6.
#[test]
fn peer_without_multiprotocol_is_sent_ipv4_and_the_ipv4_end_of_rib() {
    for caps in [
        vec![],
        vec![Capability::RouteRefresh, Capability::FourByteAsn(64496)],
    ] {
        let (mut state, mut rx) = daemon();
        originate_v4(&mut state);
        originate_v6(&mut state);

        establish(&mut state, PEER_B, AS_B, &caps);

        let to_b = sent_to(&mut state, &mut rx, PEER_B);
        assert!(announces_v4(&to_b), "{caps:?}: {to_b:?}");
        assert_eq!(count(&to_b, is_ipv4_eor), 1, "{caps:?}: {to_b:?}");
        assert!(!announces_v6(&to_b), "{caps:?}: {to_b:?}");
        assert_eq!(count(&to_b, is_ipv6_eor), 0, "{caps:?}: {to_b:?}");

        // And incremental IPv4 changes.
        state.withdraw_originated_route(n4());
        assert!(
            withdraws_v4(&sent_to(&mut state, &mut rx, PEER_B)),
            "{caps:?}"
        );
    }
}

/// <1, 1> and <2, 1>: both tables, each family's End-of-RIB once.
#[test]
fn dual_family_peer_is_sent_both_families() {
    let (mut state, mut rx) = daemon();
    originate_v4(&mut state);
    originate_v6(&mut state);

    establish(&mut state, PEER_B, AS_B, &dual());

    let to_b = sent_to(&mut state, &mut rx, PEER_B);
    assert!(announces_v4(&to_b) && announces_v6(&to_b), "{to_b:?}");
    assert_eq!(count(&to_b, is_ipv4_eor), 1, "{to_b:?}");
    assert_eq!(count(&to_b, is_ipv6_eor), 1, "{to_b:?}");
}

/// The negotiated families are the new session's, not a previous one's, in
/// both directions, whether the old session was stopped or lost its
/// connection (the path a dead session task takes too, ADR-032).
#[test]
fn a_reconnect_renegotiates_ipv4_unicast() {
    for reason in [
        TerminationReason::Unclean,
        TerminationReason::OperatorStop(None),
    ] {
        let (mut state, mut rx) = daemon();
        originate_v4(&mut state);

        // IPv6 only, then IPv4 too.
        establish(&mut state, PEER_B, AS_B, &ipv6_only());
        assert_eq!(count(&sent_to(&mut state, &mut rx, PEER_B), is_ipv4), 0);
        handle_session_terminated(&mut state, IpAddr::V4(PEER_B), reason.clone());
        drain(&mut state, &mut rx);
        establish(&mut state, PEER_B, AS_B, &dual());
        let to_b = sent_to(&mut state, &mut rx, PEER_B);
        assert!(announces_v4(&to_b), "{reason:?}: {to_b:?}");
        assert_eq!(count(&to_b, is_ipv4_eor), 1, "{reason:?}: {to_b:?}");

        // Then IPv6 only again.
        handle_session_terminated(&mut state, IpAddr::V4(PEER_B), reason.clone());
        drain(&mut state, &mut rx);
        establish(&mut state, PEER_B, AS_B, &ipv6_only());
        let to_b = sent_to(&mut state, &mut rx, PEER_B);
        assert_eq!(count(&to_b, is_ipv4), 0, "{reason:?}: {to_b:?}");
        state.withdraw_originated_route(n4());
        let to_b = sent_to(&mut state, &mut rx, PEER_B);
        assert_eq!(count(&to_b, is_ipv4), 0, "{reason:?}: {to_b:?}");
    }
}

/// A fourth peer, observing with both families.
const PEER_D: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 5);
const AS_D: u32 = 65005;

fn announce(path: &[u32]) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(
                path.iter().copied().map(Asn::new).collect(),
            )),
            PathAttribute::NextHop(RESOLVABLE_V4),
        ],
        announced: vec![n4()],
    }
}

/// The AS_PATH of the UPDATE announcing `n4()`.
fn announced_path(msgs: &[UpdateMessage]) -> Option<Vec<u32>> {
    msgs.iter()
        .filter(|m| m.announced.contains(&n4()))
        .flat_map(|m| &m.attributes)
        .find_map(|a| match a {
            PathAttribute::AsPath(p) => Some(
                p.segments()
                    .iter()
                    .flat_map(|s| s.asns().iter().map(|a| a.as_u32()))
                    .collect(),
            ),
            _ => None,
        })
}

/// A (`gr_a`: with Graceful Restart for IPv4) holds the best path for `n4()`
/// and C a longer one; B (IPv6 only) and D (both families) observe. Neither
/// path ever reaches B; D holds A's.
fn a_best_c_alternative(gr_a: &[Capability]) -> (DaemonState, Receivers) {
    let (mut state, mut rx) = daemon();
    establish(&mut state, PEER_A, AS_A, gr_a);
    establish(&mut state, PEER_B, AS_B, &ipv6_only());
    establish(&mut state, PEER_C, AS_C, &dual());
    establish(&mut state, PEER_D, AS_D, &dual());
    drain(&mut state, &mut rx);
    let feed = |state: &mut DaemonState, peer: Ipv4Addr, path: &[u32]| {
        assert!(
            state
                .on_route_update(IpAddr::V4(peer), announce(path))
                .is_none()
        );
    };
    feed(&mut state, PEER_A, &[AS_A]);
    feed(&mut state, PEER_C, &[AS_C, 65300, 65301]);
    assert_eq!(count(&sent_to(&mut state, &mut rx, PEER_B), is_ipv4), 0);
    let to_d = sent_to(&mut state, &mut rx, PEER_D);
    assert_eq!(
        announced_path(&to_d),
        Some(vec![LOCAL_AS, AS_A]),
        "{to_d:?}"
    );
    (state, rx)
}

/// A session loss re-sends what changed to the other peers (#412,
/// `repropagate_peer_prefixes_v4`): C's route replaces the lost peer's at D,
/// and is not sent to the IPv6-only B.
#[test]
fn session_loss_replacement_is_not_sent_to_an_ipv6_only_peer() {
    let (mut state, mut rx) = a_best_c_alternative(&dual());

    state.on_terminated(IpAddr::V4(PEER_A), TerminationReason::Unclean, true);

    let to_b = sent_to(&mut state, &mut rx, PEER_B);
    let to_d = sent_to(&mut state, &mut rx, PEER_D);
    assert_eq!(count(&to_b, is_ipv4), 0, "{to_b:?}");
    let replacement = Some(vec![LOCAL_AS, AS_C, 65300, 65301]);
    assert_eq!(
        announced_path(&to_d),
        replacement,
        "positive control: {to_d:?}"
    );
}

/// RFC 4724 §4.2: "Once the End-of-RIB marker for an address family is
/// received from the peer, it MUST immediately remove any routes from the peer
/// that are still marked as stale". A's stale route goes (`prune_stale_nlri`),
/// C's replaces it at D, and it is not sent to the IPv6-only B.
#[test]
fn graceful_restart_stale_prune_replacement_is_not_sent_to_an_ipv6_only_peer() {
    let mut gr_a = dual();
    gr_a.push(Capability::GracefulRestart {
        restart_flags: 0,
        restart_time: 120,
        families: vec![GracefulRestartFamily {
            afi_safi: AfiSafi::IPV4_UNICAST,
            forwarding_preserved: true,
        }],
    });
    let (mut state, mut rx) = a_best_c_alternative(&gr_a);
    state.on_terminated(IpAddr::V4(PEER_A), TerminationReason::Unclean, true);
    establish(&mut state, PEER_A, AS_A, &gr_a);
    // Conventional GR keeps the stale route's preference (RFC 9494 §1): D
    // still has A's path, and nothing has been sent for `n4()` yet.
    let to_d = sent_to(&mut state, &mut rx, PEER_D);
    assert_eq!(announced_path(&to_d), None, "{to_d:?}");
    drain(&mut state, &mut rx);

    // A's IPv4 End-of-RIB, with the route not refreshed.
    let eor = UpdateMessage {
        withdrawn: vec![],
        attributes: vec![],
        announced: vec![],
    };
    assert!(state.on_route_update(IpAddr::V4(PEER_A), eor).is_none());

    let to_b = sent_to(&mut state, &mut rx, PEER_B);
    let to_d = sent_to(&mut state, &mut rx, PEER_D);
    assert_eq!(count(&to_b, is_ipv4), 0, "{to_b:?}");
    let replacement = Some(vec![LOCAL_AS, AS_C, 65300, 65301]);
    assert_eq!(
        announced_path(&to_d),
        replacement,
        "positive control: {to_d:?}"
    );
}

/// A ROUTE-REFRESH for <1, 1> from a peer that did not negotiate it walks
/// nothing (the session passes it on: our own OPEN listed <1, 1>).
#[test]
fn ipv4_route_refresh_from_an_ipv6_only_peer_sends_nothing() {
    let (mut state, mut rx) = daemon();
    originate_v4(&mut state);
    establish(&mut state, PEER_B, AS_B, &ipv6_only());
    drain(&mut state, &mut rx);

    state.on_route_refresh(IpAddr::V4(PEER_B), AfiSafi::IPV4_UNICAST);

    let to_b = sent_to(&mut state, &mut rx, PEER_B);
    assert_eq!(count(&to_b, is_ipv4), 0, "{to_b:?}");
}

/// A required next hop (`EXACT`) is judged only at peers that would be sent
/// the route: an IPv6-only peer cannot make an IPv4 origination unmet. C, an
/// eBGP peer with both families and default settings, would be sent the
/// daemon's own address instead (RFC 4271 §5.1.3), so it is the one unmet.
#[test]
fn ipv6_only_peer_is_not_judged_for_an_ipv4_required_next_hop() {
    let (mut state, mut rx) = daemon();
    establish(&mut state, PEER_B, AS_B, &ipv6_only());
    establish(&mut state, PEER_C, AS_C, &dual());
    drain(&mut state, &mut rx);
    let route = RouteBuilder::new(n4(), Origin::Igp, AsPath::new())
        .next_hop(NextHop::V4(RESOLVABLE_V4))
        .peer_type(PeerType::Local)
        .next_hop_required()
        .build();
    let unmet: Vec<IpAddr> = state
        .unmet_required_next_hop_v4(&route)
        .into_iter()
        .map(|u| u.peer)
        .collect();
    assert_eq!(unmet, [IpAddr::V4(PEER_C)]);
}
