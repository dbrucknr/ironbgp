// daemon/route_refresh_tests.rs — issue #301: what a peer receives after it
// sends ROUTE-REFRESH.
//
// RFC 2918 §4: "If a BGP speaker receives from its peer a ROUTE-REFRESH
// message with the <AFI, SAFI> that the speaker didn't advertise to the peer
// at the session establishment time via capability advertisement, the speaker
// shall ignore such a message.  Otherwise, the BGP speaker shall re-advertise
// to that peer the Adj-RIB-Out of the <AFI, SAFI> carried in the message,
// based on its outbound route filtering policy."
//
// The session (pathvector-session `fsm/route_refresh.rs`) already drops
// requests for families our OPEN did not advertise; these tests start at
// `SessionEvent::RouteRefresh` and look at the peer's UPDATE channel, which is
// what its session writes to the wire.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

use pathvector_policy::{CommunityCondition, Reject, Term};
use pathvector_session::message::{
    Capability, CeaseError, GracefulRestartFamily, MpReachNlri, MpUnreachNlri, NotificationError,
    PathAttribute, Prefix, UpdateMessage,
};
use pathvector_session::transport::{SessionCommand, SessionEvent};
use pathvector_types::{AfiSafi, AsPath, Asn, Community, NextHop, Nlri, Origin, PeerType};
use tokio::sync::{RwLock, mpsc};

use super::deferral::SelectionDeferral;
use super::last_feasible_tests::{
    AS_A, AS_B, FixedOracle, LOCAL_AS, PEER_A, PEER_B, RESOLVABLE_V4, RESOLVABLE_V6, Receivers,
    drain, sent_to,
};
use super::tests::make_state;
use super::{DaemonState, run_event_loop};

const TAG: Community = Community::from_parts(65003, 7);

fn a() -> IpAddr {
    IpAddr::V4(PEER_A)
}

fn b() -> IpAddr {
    IpAddr::V4(PEER_B)
}

fn unicast() -> Vec<Capability> {
    vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        Capability::RouteRefresh,
    ]
}

fn p4(i: u8) -> Nlri<Ipv4Addr> {
    format!("10.{i}.0.0/16").parse().unwrap()
}

fn p6(i: u8) -> Nlri<Ipv6Addr> {
    format!("2001:db8:{i}::/48").parse().unwrap()
}

fn path(i: u8) -> PathAttribute {
    // A distinct AS_PATH per prefix, so no two routes share an UPDATE.
    PathAttribute::AsPath(AsPath::from_sequence(vec![
        Asn::new(AS_A),
        Asn::new(64512 + u32::from(i)),
    ]))
}

fn v4(i: u8, communities: &[Community]) -> UpdateMessage {
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        path(i),
        PathAttribute::NextHop(RESOLVABLE_V4),
    ];
    if !communities.is_empty() {
        attributes.push(PathAttribute::Communities(communities.to_vec()));
    }
    UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced: vec![p4(i)],
    }
}

fn v6(i: u8) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            path(i),
            PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6(RESOLVABLE_V6),
                prefixes: vec![Prefix::V6(p6(i))],
            }),
        ],
        announced: vec![],
    }
}

/// A (source) and B (observer, eBGP), both established; `b_caps` is B's OPEN.
fn net(b_caps: &[Capability]) -> (DaemonState, Receivers) {
    net_with(&unicast(), b_caps, |_| {})
}

/// [`net`] with A's OPEN given too, and `setup` run before either session is
/// established.
fn net_with(
    a_caps: &[Capability],
    b_caps: &[Capability],
    setup: impl FnOnce(&mut DaemonState),
) -> (DaemonState, Receivers) {
    let (mut state, mut rx) = make_state(LOCAL_AS, &[(a(), AS_A), (b(), AS_B)]);
    setup(&mut state);
    state.set_oracles(FixedOracle, FixedOracle);
    Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::ff".parse().unwrap());
    // Export policy for B: routes tagged `TAG` are not advertised to it.
    let reject_tag = || Term::new(CommunityCondition::new(TAG), Reject);
    state
        .export_policies
        .get_mut(&b())
        .unwrap()
        .add_term(reject_tag());
    state
        .export_policies_v6
        .get_mut(&b())
        .unwrap()
        .add_term(reject_tag());
    state.on_established(a(), PEER_A, PeerType::External, AS_A, 90, a_caps, None);
    state.on_established(b(), PEER_B, PeerType::External, AS_B, 90, b_caps, None);
    drain(&mut state, &mut rx);
    (state, rx)
}

/// What a list of UPDATEs announces, per prefix, with the path attributes it
/// carried (MP_REACH_NLRI reduced to its next hop). Panics on a withdrawal or
/// an End-of-RIB: nothing in a re-advertisement of the Adj-RIB-Out calls for
/// either here.
fn announced(msgs: &[UpdateMessage]) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for m in msgs {
        assert!(m.withdrawn.is_empty(), "unexpected withdrawal: {m:?}");
        let attrs: Vec<String> = m
            .attributes
            .iter()
            .map(|a| match a {
                PathAttribute::MpReachNlri(r) => format!("MP_REACH next hop {:?}", r.next_hop),
                PathAttribute::MpUnreachNlri(_) => panic!("unexpected MP_UNREACH: {m:?}"),
                other => format!("{other:?}"),
            })
            .collect();
        let mut prefixes: Vec<String> = m.announced.iter().map(ToString::to_string).collect();
        for a in &m.attributes {
            if let PathAttribute::MpReachNlri(r) = a {
                prefixes.extend(r.prefixes.iter().map(|p| format!("{p:?}")));
            }
        }
        assert!(!prefixes.is_empty(), "End-of-RIB or empty UPDATE: {m:?}");
        for p in prefixes {
            assert!(out.insert(p, attrs.clone()).is_none(), "announced twice");
        }
    }
    out
}

/// RFC 2918 §4, IPv4 unicast: B is sent again exactly what its Adj-RIB-Out
/// holds — every prefix, each with the attributes it was first advertised
/// with — and nothing of IPv6.
#[test]
fn rfc2918_4_ipv4_request_re_advertises_the_ipv4_adj_rib_out() {
    let (mut state, mut rx) = net(&unicast());
    for i in 1..=3 {
        assert!(state.on_route_update(a(), v4(i, &[])).is_none());
    }
    assert!(state.on_route_update(a(), v6(1)).is_none());
    let first = sent_to(&mut state, &mut rx, PEER_B);
    let first_v4: Vec<UpdateMessage> = first
        .into_iter()
        .filter(|m| !m.announced.is_empty())
        .collect();
    assert_eq!(
        announced(&first_v4).len(),
        3,
        "precondition: B holds 3 IPv4 routes"
    );

    state.on_route_refresh(b(), AfiSafi::IPV4_UNICAST);
    let again = sent_to(&mut state, &mut rx, PEER_B);

    assert_eq!(announced(&again), announced(&first_v4));
    assert_eq!(state.adj_ribs_out[&b()].len(), 3, "Adj-RIB-Out unchanged");
    assert_eq!(
        state.adj_ribs_out_v6[&b()].len(),
        1,
        "Adj-RIB-Out unchanged"
    );
}

/// RFC 2918 §4, IPv6 unicast: the IPv6 Adj-RIB-Out, and none of IPv4.
#[test]
fn rfc2918_4_ipv6_request_re_advertises_the_ipv6_adj_rib_out() {
    let (mut state, mut rx) = net(&unicast());
    assert!(state.on_route_update(a(), v4(1, &[])).is_none());
    for i in 1..=2 {
        assert!(state.on_route_update(a(), v6(i)).is_none());
    }
    let first_v6: Vec<UpdateMessage> = sent_to(&mut state, &mut rx, PEER_B)
        .into_iter()
        .filter(|m| m.announced.is_empty())
        .collect();
    assert_eq!(announced(&first_v6).len(), 2, "precondition");

    state.on_route_refresh(b(), AfiSafi::IPV6_UNICAST);
    let again = sent_to(&mut state, &mut rx, PEER_B);

    assert_eq!(announced(&again), announced(&first_v6));
}

/// RFC 2918 §4: "based on its outbound route filtering policy". B's export
/// policy rejects routes tagged `TAG`; the tagged route is not in its
/// Adj-RIB-Out and is not sent on refresh either.
#[test]
fn rfc2918_4_re_advertisement_follows_the_export_policy() {
    let (mut state, mut rx) = net(&unicast());
    assert!(state.on_route_update(a(), v4(1, &[])).is_none());
    assert!(state.on_route_update(a(), v4(2, &[TAG])).is_none());
    let first = sent_to(&mut state, &mut rx, PEER_B);
    assert_eq!(
        announced(&first).keys().cloned().collect::<Vec<_>>(),
        vec![p4(1).to_string()],
        "precondition: the export policy keeps 10.2/16 from B"
    );

    state.on_route_refresh(b(), AfiSafi::IPV4_UNICAST);
    let again = sent_to(&mut state, &mut rx, PEER_B);

    assert_eq!(announced(&again), announced(&first));
}

/// A request for a family that was not negotiated with B: B did not advertise
/// IPv6 unicast, so it was never sent any and has no IPv6 Adj-RIB-Out to
/// re-advertise. Nothing is sent — in particular no IPv6 route.
#[test]
fn request_for_a_family_not_negotiated_sends_nothing() {
    let b_caps = vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::RouteRefresh,
    ];
    let (mut state, mut rx) = net(&b_caps);
    assert!(state.on_route_update(a(), v4(1, &[])).is_none());
    assert!(state.on_route_update(a(), v6(1)).is_none());
    drain(&mut state, &mut rx);

    state.on_route_refresh(b(), AfiSafi::IPV6_UNICAST);
    assert_eq!(sent_to(&mut state, &mut rx, PEER_B), vec![]);
}

/// RFC 2918 §4, "didn't advertise ... shall ignore": a family we never
/// advertise (the session filters these first; the daemon holds no
/// Adj-RIB-Out for them either).
#[test]
fn request_for_a_family_we_do_not_advertise_sends_nothing() {
    let (mut state, mut rx) = net(&unicast());
    assert!(state.on_route_update(a(), v4(1, &[])).is_none());
    drain(&mut state, &mut rx);

    state.on_route_refresh(b(), AfiSafi::EVPN);
    assert_eq!(sent_to(&mut state, &mut rx, PEER_B), vec![]);
}

// ── Requests the daemon ignores by choice ─────────────────────────────────
//
// RFC 2918 does not cover these; ignoring them is a local decision, recorded
// in `pathvector-session/RFC.md`.

/// Unicast plus Graceful Restart for both families, so that each peer blocks
/// RFC 4724 §4.1 selection deferral until its End-of-RIB.
fn unicast_gr() -> Vec<Capability> {
    let mut caps = unicast();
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
    caps
}

fn is_ipv4_eor(m: &UpdateMessage) -> bool {
    m.withdrawn.is_empty() && m.attributes.is_empty() && m.announced.is_empty()
}

fn is_ipv6_eor(m: &UpdateMessage) -> bool {
    m.withdrawn.is_empty()
        && m.announced.is_empty()
        && m.attributes
            == [PathAttribute::MpUnreachNlri(MpUnreachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                prefixes: vec![],
            })]
}

/// A refresh while RFC 4724 §4.1 selection deferral holds the family sends
/// nothing: nothing has been advertised to re-advertise, and the gate-open
/// dump will send the whole table. When the gate opens, B receives that dump
/// exactly once — each IPv4 route once, then one End-of-RIB per family — so
/// the refresh neither leaked routes early nor duplicated the dump. IPv6 is
/// the empty family: its dump is the End-of-RIB alone. Once released, a
/// refresh is answered as usual: the IPv4 table again with no End-of-RIB, and
/// nothing for the empty IPv6 table.
#[test]
fn a_refresh_during_selection_deferral_is_covered_by_the_gate_open_dump() {
    let (mut state, mut rx) = net_with(&unicast_gr(), &unicast_gr(), |state| {
        state.selection_deferral = SelectionDeferral::new(std::time::Instant::now(), 120);
    });
    for i in 1..=2 {
        assert!(state.on_route_update(a(), v4(i, &[])).is_none());
    }
    assert!(state.selection_deferral.v4_deferred(), "precondition");
    assert!(state.selection_deferral.v6_deferred(), "precondition");
    assert_eq!(sent_to(&mut state, &mut rx, PEER_B), vec![], "precondition");

    state.on_route_refresh(b(), AfiSafi::IPV4_UNICAST);
    state.on_route_refresh(b(), AfiSafi::IPV6_UNICAST);
    assert_eq!(
        sent_to(&mut state, &mut rx, PEER_B),
        vec![],
        "nothing is sent while the families are deferred"
    );

    state.force_release_selection_deferral();
    let dump = sent_to(&mut state, &mut rx, PEER_B);
    assert_eq!(
        dump.iter().filter(|m| is_ipv4_eor(m)).count(),
        1,
        "{dump:?}"
    );
    assert_eq!(
        dump.iter().filter(|m| is_ipv6_eor(m)).count(),
        1,
        "{dump:?}"
    );
    let routes: Vec<UpdateMessage> = dump
        .into_iter()
        .filter(|m| !is_ipv4_eor(m) && !is_ipv6_eor(m))
        .collect();
    assert_eq!(
        announced(&routes).keys().cloned().collect::<Vec<_>>(),
        vec![p4(1).to_string(), p4(2).to_string()],
        "each route once"
    );

    state.on_route_refresh(b(), AfiSafi::IPV6_UNICAST);
    assert_eq!(
        sent_to(&mut state, &mut rx, PEER_B),
        vec![],
        "empty IPv6 table: nothing, and no End-of-RIB"
    );
    state.on_route_refresh(b(), AfiSafi::IPV4_UNICAST);
    assert_eq!(
        announced(&sent_to(&mut state, &mut rx, PEER_B)),
        announced(&routes)
    );
}

/// A refresh from a session the daemon has already decided to reset sends
/// nothing: the reset is the recovery, and the next session gets a full dump.
#[test]
fn a_refresh_from_a_closing_session_sends_nothing() {
    let (mut state, mut rx) = net(&unicast());
    assert!(state.on_route_update(a(), v4(1, &[])).is_none());
    assert!(state.on_route_update(a(), v6(1)).is_none());
    drain(&mut state, &mut rx);

    state.closing.close(b());
    state.on_route_refresh(b(), AfiSafi::IPV4_UNICAST);
    state.on_route_refresh(b(), AfiSafi::IPV6_UNICAST);
    assert_eq!(sent_to(&mut state, &mut rx, PEER_B), vec![]);

    // The closing guard is what held it back: once the session is
    // forgotten, the same request is answered.
    state.closing.forget(b());
    state.on_route_refresh(b(), AfiSafi::IPV4_UNICAST);
    assert_eq!(announced(&sent_to(&mut state, &mut rx, PEER_B)).len(), 1);
}

// ── Through `run_event_loop` ──────────────────────────────────────────────

/// The re-advertisement uses the peer's ordinary UPDATE channel, with the
/// same overflow handling as the table dump (#281): a refresh that does not
/// fit stalls B, and the event loop resets it with Cease / Out of Resources
/// (RFC 4486 §4 subcode 8), the same as for any other overflow. No bypass:
/// nothing beyond the channel's capacity is queued.
#[tokio::test]
async fn a_refresh_larger_than_the_channel_is_bounded_like_a_table_dump() {
    let (mut state, mut rx) = net(&unicast());
    let capacity = rx[&b()].max_capacity();
    let routes = u8::try_from(capacity + 8).unwrap();
    // Distinct attributes: one UPDATE each. Drained as they go, so the
    // incremental advertisements fit.
    for i in 1..=routes {
        assert!(state.on_route_update(a(), v4(i, &[])).is_none());
        drain(&mut state, &mut rx);
    }
    assert_eq!(state.adj_ribs_out[&b()].len(), usize::from(routes));

    let (b_tx, mut b_commands) = mpsc::channel(8);
    let stop_senders = Arc::new(Mutex::new(HashMap::from([(b(), b_tx)])));
    let state = Arc::new(RwLock::new(state));
    let (event_tx, event_rx) = mpsc::channel(1);
    event_tx
        .send((b(), SessionEvent::RouteRefresh(AfiSafi::IPV4_UNICAST)))
        .await
        .unwrap();
    drop(event_tx);
    run_event_loop(event_rx, Arc::clone(&state), stop_senders, None).await;

    let b_rx = rx.get_mut(&b()).unwrap();
    let queued = std::iter::from_fn(|| b_rx.try_recv().ok()).count();
    assert_eq!(queued, capacity, "the channel, and nothing past it");
    match b_commands.try_recv() {
        Ok(SessionCommand::AutomaticStop(n)) => assert_eq!(
            n.error,
            NotificationError::Cease(CeaseError::OutOfResources)
        ),
        other => panic!("expected AutomaticStop, got {other:?}"),
    }
}

/// The same path with room to spare: through the event loop, B receives its
/// Adj-RIB-Out and is not reset.
#[tokio::test]
async fn the_event_loop_answers_a_refresh_event() {
    let (mut state, mut rx) = net(&unicast());
    assert!(state.on_route_update(a(), v4(1, &[])).is_none());
    let first = sent_to(&mut state, &mut rx, PEER_B);

    let (b_tx, mut b_commands) = mpsc::channel(8);
    let stop_senders = Arc::new(Mutex::new(HashMap::from([(b(), b_tx)])));
    let state = Arc::new(RwLock::new(state));
    let (event_tx, event_rx) = mpsc::channel(1);
    event_tx
        .send((b(), SessionEvent::RouteRefresh(AfiSafi::IPV4_UNICAST)))
        .await
        .unwrap();
    drop(event_tx);
    run_event_loop(event_rx, Arc::clone(&state), stop_senders, None).await;

    let b_rx = rx.get_mut(&b()).unwrap();
    let again: Vec<UpdateMessage> = std::iter::from_fn(|| b_rx.try_recv().ok()).collect();
    assert_eq!(announced(&again), announced(&first));
    assert!(b_commands.try_recv().is_err(), "B is not reset");
}
