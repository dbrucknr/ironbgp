use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

use ironbgp_policy::DefaultAction;
use ironbgp_types::{AsPath, Asn, NextHop, Nlri, Origin, PeerType};

use crate::config;
use crate::daemon::*;

// ── helpers ───────────────────────────────────────────────────────────────

fn nlri(s: &str) -> Nlri<Ipv4Addr> {
    s.parse().unwrap()
}

fn base_route(prefix: &str, nh: Ipv4Addr, pt: PeerType) -> ironbgp_rib::Route<Ipv4Addr> {
    RouteBuilder::new(
        nlri(prefix),
        Origin::Igp,
        AsPath::from_sequence(vec![Asn::new(65002)]),
    )
    .next_hop(NextHop::V4(nh))
    .peer_type(pt)
    .build()
}

/// Build a `DaemonState` where every peer's outbound channel has `capacity`.
/// Returns the state and a map of receivers so the caller can drain channels.
fn make_capped(
    peers: &[(IpAddr, u32)],
    capacity: usize,
) -> (DaemonState, HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>) {
    let mut senders = HashMap::new();
    let mut receivers = HashMap::new();
    for &(ip, _) in peers {
        let (tx, rx) = mpsc::channel(capacity);
        senders.insert(ip, tx);
        receivers.insert(ip, rx);
    }
    let peer_configs: Vec<config::PeerConfig> = peers
        .iter()
        .map(|&(address, remote_as)| config::PeerConfig {
            ebgp_multihop: None,
            ttl_security_hops: None,
            address,
            port: 179,
            import_default_v6: None,
            md5_password: None,
            remote_as,
            import_default: Some(config::ImportDefault::Accept),
            export_default: Some(config::ExportDefault::Accept),
            is_rr_client: false,
            next_hop_self: false,
            originated_next_hop_v4: Default::default(),
            originated_next_hop_v6: Default::default(),
            hold_time: None,
            shutdown_message: None,
            connect_retry_time: None,
            advertisement_interval: None,
            max_prefixes_v4: None,
            max_prefixes_v6: None,
            max_prefixes_restart: None,
            idle_hold_time: None,
            max_idle_hold_time: None,
            automatic_retry_limit: None,
            role: None,
            confederation_member: false,
            stale_route_time: Default::default(),
            blackhole_authorized_prefixes: None,
        })
        .collect();
    let state = DaemonState::new(
        65001,
        Ipv4Addr::new(10, 0, 0, 1),
        None,
        None,
        None, // confederation_id (RFC 5065 — TODO: thread real value)
        &peer_configs,
        senders,
        vec![],
    );
    (state, receivers)
}

/// What the event loop does when a session's queue has room again: delivers
/// every wait for room the pumps asked for (see `daemon::pump`).
fn room_again(state: &mut DaemonState) {
    for request in state.room.take() {
        state.on_room(request.peer, request.generation);
    }
}

/// Every UPDATE queued for a peer so far.
fn drain(rx: &mut mpsc::Receiver<UpdateMessage>) -> Vec<UpdateMessage> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn is_eor_v4(u: &UpdateMessage) -> bool {
    u.withdrawn.is_empty() && u.attributes.is_empty() && u.announced.is_empty()
}

fn is_eor_v6(u: &UpdateMessage) -> bool {
    u.withdrawn.is_empty()
        && u.announced.is_empty()
        && matches!(
            u.attributes.as_slice(),
            [PathAttribute::MpUnreachNlri(m)] if m.prefixes.is_empty()
        )
}

/// Two eBGP peers, `a` (queue of 64) and `b` (queue of `b_capacity`), both
/// Established, `a` having announced 192.168.0.0/16. Returns `b`'s queue,
/// emptied.
fn two_peers_b_learns_route(
    b_capacity: usize,
) -> (DaemonState, IpAddr, IpAddr, mpsc::Receiver<UpdateMessage>) {
    let peer_a: IpAddr = "10.0.0.2".parse().unwrap();
    let peer_b: IpAddr = "10.0.0.3".parse().unwrap();
    let (mut state, mut receivers) = make_capped(&[(peer_a, 65002), (peer_b, 65003)], 64);
    let (tx_b, mut rx_b) = mpsc::channel(b_capacity);
    state.update_senders.insert(peer_b, tx_b);
    for (peer, asn) in [(peer_a, 65002), (peer_b, 65003)] {
        state.on_established(peer, must_v4(peer), PeerType::External, asn, 90, &[], None);
    }
    state.on_route_update(
        peer_a,
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                PathAttribute::NextHop(must_v4(peer_a)),
            ],
            announced: vec![nlri("192.168.0.0/16")],
        },
    );
    state.flush_pending();
    // Room for whatever is left (End-of-RIB, the route), as often as needed.
    let mut held = Vec::new();
    for _ in 0..4 {
        held.extend(drain(&mut rx_b));
        room_again(&mut state);
    }
    held.extend(drain(&mut rx_b));
    assert!(
        held.iter()
            .any(|u| u.announced.contains(&nlri("192.168.0.0/16"))),
        "{held:?}"
    );
    drop(receivers.remove(&peer_a));
    (state, peer_a, peer_b, rx_b)
}

/// Fill a channel with a dummy UPDATE so the next `try_send` fails.
fn fill_channel(state: &DaemonState, peer: IpAddr) {
    let tx = state.update_senders.get(&peer).unwrap();
    tx.try_send(UpdateMessage {
        withdrawn: vec![nlri("0.0.0.0/0")],
        attributes: vec![],
        announced: vec![],
    })
    .expect("channel must have room for the fill message");
}

// ── A full queue: wait for room, never reset (#281) ──────────────────────
//
// RFC 4271 has no rule that closes a session because the local queue toward it
// is full; RFC 9687's SendHoldTimer closes one whose peer reads nothing. So a
// full queue only delays: nothing is closed, the work stays owed, the pump asks
// the event loop to wait for room, and the work goes out, built from the
// Adj-RIB-Out at that time, once there is room.

/// RFC 4271 §9.1.3, RFC 4724 §2: the dump, then End-of-RIB, however little
/// room the queue has.
#[test]
fn on_established_with_a_full_queue_waits_then_sends_the_dump_and_end_of_rib() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, mut rx) = make_capped(&[(peer_ip, 1)], 1);
    let mut rx = rx.remove(&peer_ip).unwrap();
    let src = PeerId::new(IpAddr::V4("10.0.0.9".parse::<Ipv4Addr>().unwrap()));
    state.rib_insert_v4(
        src,
        base_route(
            "10.0.0.0/8",
            "10.0.0.9".parse().unwrap(),
            PeerType::External,
        ),
    );
    fill_channel(&state, peer_ip);

    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );
    assert!(
        !state.closing.is_closing(peer_ip),
        "a full queue closed the session"
    );
    let waits = state.room.take();
    assert_eq!(waits.len(), 1, "one wait for room");
    assert_eq!(waits[0].peer, peer_ip);

    let mut sent = Vec::new();
    for request in waits {
        sent.extend(drain(&mut rx));
        state.on_room(request.peer, request.generation);
    }
    for _ in 0..3 {
        sent.extend(drain(&mut rx));
        room_again(&mut state);
    }
    sent.extend(drain(&mut rx));
    // The fill message, the route, End-of-RIB: in that order, once each.
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert!(sent[1].announced.contains(&nlri("10.0.0.0/8")), "{sent:?}");
    assert!(is_eor_v4(&sent[2]), "{sent:?}");
    assert!(state.room.take().is_empty(), "nothing left to wait for");
}

/// The withdrawal a teardown owes another peer waits for room in that peer's
/// queue; neither session is closed for it.
#[test]
fn on_terminated_with_a_full_queue_waits_then_sends_the_withdrawal() {
    let (mut state, peer_a, peer_b, mut rx_b) = two_peers_b_learns_route(1);
    fill_channel(&state, peer_b);

    state.on_terminated(peer_a, TerminationReason::Unclean, true);
    assert!(!state.closing.is_closing(peer_b));
    assert_eq!(drain(&mut rx_b).len(), 1, "only the fill message so far");
    room_again(&mut state);
    let sent = drain(&mut rx_b);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].withdrawn, vec![nlri("192.168.0.0/16")]);
}

#[test]
fn set_import_default_with_a_full_queue_waits_then_sends_the_withdrawal() {
    let (mut state, peer_a, peer_b, mut rx_b) = two_peers_b_learns_route(1);
    fill_channel(&state, peer_b);

    state.set_import_default(peer_a, DefaultAction::Reject);
    state.flush_pending();
    assert!(!state.closing.is_closing(peer_b));
    assert_eq!(drain(&mut rx_b).len(), 1, "only the fill message so far");
    room_again(&mut state);
    let sent = drain(&mut rx_b);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].withdrawn, vec![nlri("192.168.0.0/16")]);
}

/// A change made while the earlier one waits replaces it: what goes out is
/// built from the Adj-RIB-Out when it is sent (RFC 4271 §3.1), not the older
/// decision. Announced then withdrawn while waiting, a route the peer never
/// had is not sent at all.
#[test]
fn a_route_announced_and_withdrawn_while_waiting_is_never_sent() {
    let (mut state, peer_a, peer_b, mut rx_b) = two_peers_b_learns_route(1);
    fill_channel(&state, peer_b);
    let attrs = vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
        PathAttribute::NextHop(must_v4(peer_a)),
    ];
    state.on_route_update(
        peer_a,
        UpdateMessage {
            withdrawn: vec![],
            attributes: attrs,
            announced: vec![nlri("172.16.0.0/12")],
        },
    );
    state.flush_pending();
    state.on_route_update(
        peer_a,
        UpdateMessage {
            withdrawn: vec![nlri("172.16.0.0/12")],
            attributes: vec![],
            announced: vec![],
        },
    );
    state.flush_pending();
    drain(&mut rx_b);
    for _ in 0..3 {
        room_again(&mut state);
    }
    let sent = drain(&mut rx_b);
    assert!(
        sent.iter()
            .all(|u| !u.announced.contains(&nlri("172.16.0.0/12"))),
        "a stale announcement went out: {sent:?}"
    );
}

/// RFC 4724 §2: one End-of-RIB per family, each after that family's initial
/// update, with room for one message at a time.
#[test]
fn each_family_gets_one_end_of_rib_after_its_dump_one_slot_at_a_time() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, mut rx) = make_capped(&[(peer_ip, 1)], 1);
    let mut rx = rx.remove(&peer_ip).unwrap();
    Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::1".parse().unwrap());
    let src = PeerId::new(IpAddr::V4("10.0.0.9".parse::<Ipv4Addr>().unwrap()));
    state.rib_insert_v4(
        src,
        base_route(
            "10.0.0.0/8",
            "10.0.0.9".parse().unwrap(),
            PeerType::External,
        ),
    );
    let v6_caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &v6_caps,
        None,
    );
    let mut sent = Vec::new();
    for _ in 0..6 {
        sent.extend(drain(&mut rx));
        room_again(&mut state);
    }
    sent.extend(drain(&mut rx));
    assert!(!state.closing.is_closing(peer_ip));
    assert_eq!(sent.len(), 3, "{sent:?}");
    let route = sent
        .iter()
        .position(|u| u.announced.contains(&nlri("10.0.0.0/8")))
        .expect("the route");
    let eor_v4: Vec<_> = (0..sent.len()).filter(|&i| is_eor_v4(&sent[i])).collect();
    let eor_v6: Vec<_> = (0..sent.len()).filter(|&i| is_eor_v6(&sent[i])).collect();
    assert_eq!(eor_v4.len(), 1, "{sent:?}");
    assert_eq!(eor_v6.len(), 1, "{sent:?}");
    assert!(
        eor_v4[0] > route,
        "IPv4 End-of-RIB before the IPv4 dump: {sent:?}"
    );
}

/// The heartbeat sends what a session is still owed when the wake-up that said
/// its queue has room again was lost.
#[tokio::test]
async fn the_heartbeat_sends_what_a_lost_wake_up_left_owed() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, mut rx) = make_capped(&[(peer_ip, 1)], 1);
    let mut rx = rx.remove(&peer_ip).unwrap();
    let src = PeerId::new(IpAddr::V4("10.0.0.9".parse::<Ipv4Addr>().unwrap()));
    state.rib_insert_v4(
        src,
        base_route(
            "10.0.0.0/8",
            "10.0.0.9".parse().unwrap(),
            PeerType::External,
        ),
    );
    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );
    // The route fills the queue, so End-of-RIB waits for room; that wait is
    // taken here and dropped, so nothing will say there is room.
    assert!(!state.room.take().is_empty());
    let first = drain(&mut rx);
    assert_eq!(first.len(), 1);
    assert!(first[0].announced.contains(&nlri("10.0.0.0/8")));
    assert!(state.has_outbound_work());

    let state = Arc::new(RwLock::new(state));
    crate::daemon::event_loop::on_heartbeat(&state).await;
    let sent = drain(&mut rx);
    assert!(sent.len() == 1 && is_eor_v4(&sent[0]), "{sent:?}");
    assert!(!state.read().await.has_outbound_work());
}

/// With room for the dump and both End-of-RIBs, everything goes at once and
/// nothing waits.
#[test]
fn a_queue_with_room_for_everything_sends_it_all_at_once() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, mut rx) = make_capped(&[(peer_ip, 3)], 3);
    let mut rx = rx.remove(&peer_ip).unwrap();
    Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::1".parse().unwrap());
    let src = PeerId::new(IpAddr::V4("10.0.0.9".parse::<Ipv4Addr>().unwrap()));
    state.rib_insert_v4(
        src,
        base_route(
            "10.0.0.0/8",
            "10.0.0.9".parse().unwrap(),
            PeerType::External,
        ),
    );
    let v6_caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &v6_caps,
        None,
    );
    assert_eq!(drain(&mut rx).len(), 3);
    assert!(state.room.take().is_empty());
    assert!(!state.has_outbound_work());
}

#[test]
fn set_export_default_with_a_full_queue_waits_then_sends_the_withdrawal() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, mut rx) = make_capped(&[(peer_ip, 65002)], 1);
    let mut rx = rx.remove(&peer_ip).unwrap();
    let src = PeerId::new(IpAddr::V4("10.0.0.9".parse::<Ipv4Addr>().unwrap()));
    state.rib_insert_v4(
        src,
        base_route(
            "10.0.0.0/8",
            "10.0.0.9".parse().unwrap(),
            PeerType::External,
        ),
    );
    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );
    // The route fills the queue; End-of-RIB waits behind it.
    state.set_export_default(peer_ip, DefaultAction::Reject);
    assert!(!state.closing.is_closing(peer_ip));
    let mut sent = Vec::new();
    for _ in 0..4 {
        sent.extend(drain(&mut rx));
        room_again(&mut state);
    }
    sent.extend(drain(&mut rx));
    // The route, End-of-RIB, then the withdrawal.
    assert!(sent[0].announced.contains(&nlri("10.0.0.0/8")), "{sent:?}");
    assert!(
        sent.iter()
            .any(|u| u.withdrawn.contains(&nlri("10.0.0.0/8"))),
        "{sent:?}"
    );
    assert_eq!(sent.iter().filter(|u| is_eor_v4(u)).count(), 1, "{sent:?}");
}

// ── set_import_default propagation loop ───────────────────────────────────

#[test]
fn set_import_default_propagates_to_established_peer() {
    let peer_a: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let peer_b: Ipv4Addr = "10.0.0.3".parse().unwrap();
    let (mut state, mut receivers) = make_capped(
        &[(IpAddr::V4(peer_a), 65002), (IpAddr::V4(peer_b), 65003)],
        64,
    );

    state.on_established(
        IpAddr::V4(peer_a),
        peer_a,
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );
    state.on_established(
        IpAddr::V4(peer_b),
        peer_b,
        PeerType::External,
        65003,
        90,
        &[],
        None,
    );

    // Announce a route from peer_a via on_route_update so that it is
    // properly recorded in Adj-RIB-In, Loc-RIB, AND peer_b's Adj-RIB-Out.
    state.on_route_update(
        IpAddr::V4(peer_a),
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                PathAttribute::NextHop(peer_a),
            ],
            announced: vec![nlri("10.0.0.0/8")],
        },
    );

    // Drain the UPDATE that on_route_update propagated so receivers are clear.
    state.flush_pending();
    receivers
        .get_mut(&IpAddr::V4(peer_b))
        .unwrap()
        .try_recv()
        .ok();
    receivers
        .get_mut(&IpAddr::V4(peer_a))
        .unwrap()
        .try_recv()
        .ok();

    // Flip the import policy to Reject — route evicted from Loc-RIB;
    // peer_b must receive a WITHDRAW.
    state.set_import_default(IpAddr::V4(peer_a), DefaultAction::Reject);
    state.flush_pending();

    receivers
        .get_mut(&IpAddr::V4(peer_b))
        .unwrap()
        .try_recv()
        .expect("peer_b must receive a WITHDRAW after set_import_default → Reject");
}

// ── flush_pending coalescing ──────────────────────────────────────────────

/// Multiple `on_route_update` calls must be coalesced into fewer outbound
/// UPDATE messages when `flush_pending` is called once after both updates.
///
/// This validates RFC 4271 §9.2 "combine as many feasible routes as
/// possible": two separate route updates with the same attribute set must
/// arrive at the peer in a single UPDATE message, not two separate ones.
#[test]
fn flush_pending_coalesces_multi_update_burst() {
    let peer_a: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let peer_b: Ipv4Addr = "10.0.0.3".parse().unwrap();
    let (mut state, mut receivers) = make_capped(
        &[(IpAddr::V4(peer_a), 65002), (IpAddr::V4(peer_b), 65003)],
        64,
    );

    state.on_established(
        IpAddr::V4(peer_a),
        peer_a,
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );
    state.on_established(
        IpAddr::V4(peer_b),
        peer_b,
        PeerType::External,
        65003,
        90,
        &[],
        None,
    );
    while receivers
        .get_mut(&IpAddr::V4(peer_a))
        .unwrap()
        .try_recv()
        .is_ok()
    {}
    while receivers
        .get_mut(&IpAddr::V4(peer_b))
        .unwrap()
        .try_recv()
        .is_ok()
    {}

    // Two separate on_route_update calls — simulating two BGP UPDATEs
    // arriving back-to-back from peer_a, each with a different prefix but
    // identical path attributes. flush_pending must combine them.
    let attrs = vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
        PathAttribute::NextHop(peer_a),
    ];
    state.on_route_update(
        IpAddr::V4(peer_a),
        UpdateMessage {
            withdrawn: vec![],
            attributes: attrs.clone(),
            announced: vec![nlri("10.0.0.0/8")],
        },
    );
    state.on_route_update(
        IpAddr::V4(peer_a),
        UpdateMessage {
            withdrawn: vec![],
            attributes: attrs,
            announced: vec![nlri("172.16.0.0/12")],
        },
    );

    // Flush once — both prefixes should be in a single UPDATE to peer_b.
    state.flush_pending();

    let msg = receivers
        .get_mut(&IpAddr::V4(peer_b))
        .unwrap()
        .try_recv()
        .expect("peer_b must receive a batched UPDATE");

    assert!(
        msg.announced.contains(&nlri("10.0.0.0/8")),
        "batched UPDATE must contain 10.0.0.0/8"
    );
    assert!(
        msg.announced.contains(&nlri("172.16.0.0/12")),
        "batched UPDATE must contain 172.16.0.0/12"
    );

    // Crucially: no second UPDATE message should be queued.
    assert!(
        receivers
            .get_mut(&IpAddr::V4(peer_b))
            .unwrap()
            .try_recv()
            .is_err(),
        "coalescing must produce a single UPDATE, not two separate ones"
    );
}

/// After peer termination, any buffered decisions for that peer must be
/// discarded — they must not be sent to the dead session.
#[test]
fn flush_pending_clears_on_terminated() {
    let peer_a: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let peer_b: Ipv4Addr = "10.0.0.3".parse().unwrap();
    let (mut state, mut receivers) = make_capped(
        &[(IpAddr::V4(peer_a), 65002), (IpAddr::V4(peer_b), 65003)],
        64,
    );

    state.on_established(
        IpAddr::V4(peer_a),
        peer_a,
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );
    state.on_established(
        IpAddr::V4(peer_b),
        peer_b,
        PeerType::External,
        65003,
        90,
        &[],
        None,
    );
    while receivers
        .get_mut(&IpAddr::V4(peer_a))
        .unwrap()
        .try_recv()
        .is_ok()
    {}
    while receivers
        .get_mut(&IpAddr::V4(peer_b))
        .unwrap()
        .try_recv()
        .is_ok()
    {}

    // Announce a route from peer_a (buffered into peer_b's pending buffer).
    state.on_route_update(
        IpAddr::V4(peer_a),
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
                PathAttribute::NextHop(peer_a),
            ],
            announced: vec![nlri("10.0.0.0/8")],
        },
    );

    // Before flushing, terminate peer_b — its buffer must be cleared.
    state.on_terminated(IpAddr::V4(peer_b), TerminationReason::Unclean, false);

    // Flush pending: peer_b has no update_sender now, so nothing is sent.
    state.flush_pending();

    // peer_b's channel must remain empty.
    assert!(
        receivers
            .get_mut(&IpAddr::V4(peer_b))
            .unwrap()
            .try_recv()
            .is_err(),
        "terminated peer must not receive buffered decisions after on_terminated"
    );
}

// ── set_export_default propagation loop ───────────────────────────────────

#[test]
fn set_export_default_propagates_to_established_peer() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, mut receivers) = make_capped(&[(peer_ip, 65002)], 64);

    // Populate Loc-RIB BEFORE establishing so the table dump sends the
    // route to peer_ip's Adj-RIB-Out.
    let src = PeerId::new(IpAddr::V4("10.0.0.9".parse::<Ipv4Addr>().unwrap()));
    state.rib_insert_v4(
        src,
        base_route(
            "10.0.0.0/8",
            "10.0.0.9".parse().unwrap(),
            PeerType::External,
        ),
    );

    state.on_established(
        peer_ip,
        must_v4(peer_ip),
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );
    // Drain the table-dump UPDATE so the receiver is clean.
    receivers.get_mut(&peer_ip).unwrap().try_recv().ok();

    // Reject all exports — peer_ip must receive a WITHDRAW.
    state.set_export_default(peer_ip, DefaultAction::Reject);

    receivers
        .get_mut(&peer_ip)
        .unwrap()
        .try_recv()
        .expect("peer must receive WITHDRAW after set_export_default → Reject");
}

#[test]
fn set_export_default_no_send_when_peer_not_established() {
    let peer_ip: IpAddr = "10.0.0.2".parse().unwrap();
    let (mut state, mut receivers) = make_capped(&[(peer_ip, 65002)], 64);

    // Peer is configured but never established — set_export_default must
    // return early without sending anything to the channel.
    let src = PeerId::new(IpAddr::V4("10.0.0.9".parse::<Ipv4Addr>().unwrap()));
    state.rib_insert_v4(
        src,
        base_route(
            "10.0.0.0/8",
            "10.0.0.9".parse().unwrap(),
            PeerType::External,
        ),
    );

    state.set_export_default(peer_ip, DefaultAction::Reject);
    assert!(
        receivers.get_mut(&peer_ip).unwrap().try_recv().is_err(),
        "no message must be sent when peer is not established"
    );
}
