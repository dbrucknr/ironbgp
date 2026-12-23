//! RFC 4271 §4.3: one UPDATE naming the same prefix in WITHDRAWN ROUTES and
//! in NLRI (issue #231).
//!
//! > An UPDATE message SHOULD NOT include the same address prefix in the
//! > WITHDRAWN ROUTES and Network Layer Reachability Information fields.
//! > However, a BGP speaker MUST be able to process UPDATE messages in
//! > this form. A BGP speaker SHOULD treat an UPDATE message of this form
//! > as though the WITHDRAWN ROUTES do not contain the address prefix.
//!
//! So the outcome must be exactly that of the same UPDATE without the
//! withdrawal: the prefix is announced with the UPDATE's attributes. The
//! clause names only the two traditional fields; RFC 4760 §3 leaves the
//! MP_REACH_NLRI / MP_UNREACH_NLRI form "undefined", so it is not tested here.

use super::*;

/// An UPDATE from AS 65009 announcing 10.1.0.0/16 with `med`, and
/// withdrawing `withdrawn`. (The `handle_update_v4` wrapper runs as AS 65002,
/// so the path must not name 65002.) It carries a community of the same value
/// too: an external peer is not sent a received MED (RFC 4271 §5.1.4), so the
/// community is what makes one route and its replacement differ for it.
fn announce_with_med(med: u32, withdrawn: Vec<Nlri<Ipv4Addr>>) -> UpdateMessage {
    UpdateMessage {
        withdrawn,
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65009)])),
            PathAttribute::NextHop(Ipv4Addr::new(10, 0, 0, 2)),
            PathAttribute::Med(med),
            PathAttribute::Communities(vec![Community::new(med)]),
        ],
        announced: vec![nlri("10.1.0.0/16")],
    }
}

/// With no earlier route, the prefix ends up announced, not absent.
#[test]
fn a_prefix_both_withdrawn_and_announced_is_announced() {
    let mut rib = LocRib::new();
    let mut ari = fresh_ari();
    handle_update_v4(
        peer(),
        announce_with_med(20, vec![nlri("10.1.0.0/16")]),
        &mut ari,
        &mut rib,
        &accept_all(),
        PeerType::External,
    );

    assert!(
        ari.get(&nlri("10.1.0.0/16")).is_some(),
        "the Adj-RIB-In must hold the announced route"
    );
    let best = rib
        .best(&nlri("10.1.0.0/16"))
        .expect("the prefix must be announced, as if WITHDRAWN ROUTES did not name it");
    assert_eq!(best.med(), Some(Med::new(20)));
}

/// With an earlier route, the UPDATE replaces it: the new attributes stand.
#[test]
fn a_prefix_both_withdrawn_and_announced_replaces_the_earlier_route() {
    let mut rib = LocRib::new();
    let mut ari = fresh_ari();
    handle_update_v4(
        peer(),
        announce_with_med(10, vec![]),
        &mut ari,
        &mut rib,
        &accept_all(),
        PeerType::External,
    );
    handle_update_v4(
        peer(),
        announce_with_med(20, vec![nlri("10.1.0.0/16")]),
        &mut ari,
        &mut rib,
        &accept_all(),
        PeerType::External,
    );

    let best = rib
        .best(&nlri("10.1.0.0/16"))
        .expect("the prefix must still be announced");
    assert_eq!(
        best.med(),
        Some(Med::new(20)),
        "the UPDATE's attributes apply"
    );
    assert_eq!(ari.len(), 1);
}

/// Through the daemon: the kernel is left with the route and the other peer
/// is left with an announcement, not a withdrawal.
#[test]
fn a_prefix_both_withdrawn_and_announced_stays_installed_and_advertised() {
    let peer_a: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let peer_b: Ipv4Addr = "10.0.0.3".parse().unwrap();
    let (mut state, mut rxs) = make_state(
        65001,
        &[(IpAddr::V4(peer_a), 65009), (IpAddr::V4(peer_b), 65003)],
    );
    let fib = with_recording_fib(&mut state);
    for (ip, asn) in [(peer_a, 65009), (peer_b, 65003)] {
        state.on_established(IpAddr::V4(ip), ip, PeerType::External, asn, 90, &[], None);
    }
    drain_all(&mut rxs);

    state.on_route_update(IpAddr::V4(peer_a), announce_with_med(10, vec![]));
    state.flush_pending();
    drain_all(&mut rxs);

    state.on_route_update(
        IpAddr::V4(peer_a),
        announce_with_med(20, vec![nlri("10.1.0.0/16")]),
    );
    state.flush_pending();

    assert!(state.rib.loc_rib.best(&nlri("10.1.0.0/16")).is_some());

    let last_fib = fib
        .v4_changes()
        .into_iter()
        .rfind(|c| match c {
            BestPathChange::Announced(n, _) | BestPathChange::Withdrawn(n) => {
                *n == nlri("10.1.0.0/16")
            }
            BestPathChange::Unchanged => false,
        })
        .expect("the FIB must be told about the prefix");
    assert!(
        matches!(&last_fib, BestPathChange::Announced(_, r) if r.med == Some(Med::new(20))),
        "the kernel must be left with the new route, got {last_fib:?}"
    );

    // The replacement may wait out peer B's MRAI window; run it out.
    let past = crate::daemon::MraiInstant::now()
        .checked_sub(crate::daemon::MRAI + std::time::Duration::from_secs(1))
        .expect("monotonic clock far enough from its epoch");
    state.mrai.backdate_peer(IpAddr::V4(peer_b), past);
    state.flush_mrai_pending();
    state.flush_pending();

    let rx = rxs.get_mut(&IpAddr::V4(peer_b)).unwrap();
    let mut announced = false;
    while let Ok(m) = rx.try_recv() {
        assert!(
            !m.withdrawn.contains(&nlri("10.1.0.0/16")),
            "peer B must not be sent a withdrawal of the prefix"
        );
        announced |= m.announced.contains(&nlri("10.1.0.0/16"));
    }
    assert!(announced, "peer B must be sent the replacement route");
}
