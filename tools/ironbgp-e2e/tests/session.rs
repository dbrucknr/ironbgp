//! End-to-end tests for BGP session lifecycle.
//!
//! RFC 4271 §8 — BGP finite state machine.
//! RFC 4724 §2 — End-of-RIB marker acceptance.
//! Scenarios covered:
//!   - Session reaches Established (OPEN + KEEPALIVE exchange)
//!   - Peer state fields are populated correctly after establishment
//!   - list_peers returns the correct peer
//!   - GoBGP receives our EOR marker, and the session goes on
//!
//! NEXT_HOP is outside every announced prefix: a route that covers its own next
//! hop, resolved only by the container's default route, would resolve itself once
//! installed and is not selected (RFC 4271 §9.1.2).

use std::{process::Command, time::Duration};

use ironbgp_client::{
    DaemonClient,
    types::{
        AddPeerParams, Origin, OriginateRouteParams, OriginatedNextHop, PeerType, SessionState,
    },
};
use ironbgp_e2e::{
    GOBGPD_BGP_PORT, Harness, container_logs_plain, gobgp_end_of_rib_received,
    gobgp_gr_negotiated_for_ipv4_unicast, gobgp_messages, gobgp_neighbor, gobgp_paths,
    gobgp_received_restart_flags, wait_for_established, wait_for_gobgp_neighbor,
    wait_for_gobgp_rib_entry, wait_for_gobgp_rib_withdrawn, wait_for_gobgp_rib_withdrawn_by,
    wait_for_route, wait_for_route_withdrawn,
};

fn gr_blackhole_params(prefix: &str) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: "10.0.0.1".parse().unwrap(),
        origin: Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: ironbgp_client::types::NextHopRequirement::default(),
    }
}

/// RFC 4271 §8.2.2 — verify the FSM reaches Established and the management API
/// reflects the correct session state.
#[tokio::test]
async fn session_reaches_established() {
    let h = Harness::new().await;
    // Harness::new() already waited for Established — this is a final assertion.
    let peer = h.client.clone().get_peer(h.peer.into()).await.unwrap();

    assert_eq!(
        peer.session_state,
        SessionState::Established,
        "session must be Established after harness setup"
    );
}

/// The peer state should expose the correct AS numbers and peer type.
/// RFC 4271 §4.2 — the AS number and Hold Time come from the OPEN; §1.1 — a peer in another AS is external.
#[tokio::test]
async fn peer_state_fields_correct_after_established() {
    let h = Harness::new().await;
    let peer = h.client.clone().get_peer(h.peer.into()).await.unwrap();

    assert_eq!(peer.remote_as, 65001, "GoBGP advertises AS 65001");
    assert_eq!(peer.local_as, 65002, "ironbgpd runs AS 65002");
    assert_eq!(
        peer.peer_type,
        Some(PeerType::External),
        "65001 ≠ 65002 → eBGP"
    );
    assert!(
        peer.hold_time > 0,
        "hold_time must be negotiated and non-zero"
    );
    assert!(
        peer.uptime_seconds < 60,
        "session was just established — uptime should be very small"
    );
}

/// list_peers must include the GoBGP peer.
/// No RFC clause: this checks the management API.
#[tokio::test]
async fn list_peers_includes_gobgp_peer() {
    let h = Harness::new().await;
    let peers = h.client.clone().list_peers().await.unwrap();

    assert_eq!(peers.len(), 1, "exactly one peer configured");
    assert_eq!(peers[0].session_state, SessionState::Established,);
}

/// After the daemon is stopped, re-connecting a fresh client should time out
/// on session establishment.  This test verifies the polling deadline fires
/// correctly — returning `Err` — rather than hanging forever.
#[tokio::test]
async fn wait_for_established_respects_deadline() {
    // Connect to a port with nothing listening — the session will never establish.
    let mut client = ironbgp_client::IronbgpClient::connect("http://127.0.0.1:1").unwrap();

    // The deadline fires after 1 s and returns Err; the whole call completes
    // well within our 3 s guard.
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        wait_for_established(
            &mut client,
            "127.0.0.1".parse::<std::net::IpAddr>().unwrap(),
            Duration::from_secs(1),
        ),
    )
    .await;

    // Outer timeout must NOT have fired — the inner deadline returned first.
    assert!(result.is_ok(), "wait_for_established hung for > 3 s");
    // Must have returned Err (deadline expired), not Ok.
    assert!(
        result.unwrap().is_err(),
        "wait_for_established should return Err on deadline, not Ok"
    );
}

/// `wait_for_route` must fire its deadline and return `Err` rather than
/// hanging forever when no route ever appears.
#[tokio::test]
async fn wait_for_route_respects_deadline() {
    // Nothing is listening on port 1 — every gRPC call will fail, so the
    // route will never appear and the deadline must fire.
    let mut client = ironbgp_client::IronbgpClient::connect("http://127.0.0.1:1").unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(3),
        wait_for_route(&mut client, "10.0.0.0/8", Duration::from_secs(1)),
    )
    .await;

    assert!(result.is_ok(), "wait_for_route hung for > 3 s");
    assert!(
        result.unwrap().is_err(),
        "wait_for_route should return Err on deadline, not Ok"
    );
}

/// `wait_for_route_withdrawn` must fire its deadline and return `Err` rather
/// than hanging forever when the route is never withdrawn.
#[tokio::test]
async fn wait_for_route_withdrawn_respects_deadline() {
    // Nothing is listening on port 1 — every gRPC call fails, so
    // `Ok(None)` (route absent) is never observed and the deadline must fire.
    let mut client = ironbgp_client::IronbgpClient::connect("http://127.0.0.1:1").unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(3),
        wait_for_route_withdrawn(&mut client, "10.0.0.0/8", Duration::from_secs(1)),
    )
    .await;

    assert!(result.is_ok(), "wait_for_route_withdrawn hung for > 3 s");
    assert!(
        result.unwrap().is_err(),
        "wait_for_route_withdrawn should return Err on deadline, not Ok"
    );
}

// ── RFC 4724 §2 — End-of-RIB send and receive ────────────────────────────────
//
// Send side: GoBGP records the End-of-RIB it received, per address family.
// Receive side: ironbgpd records GoBGP's, and exposes it in PeerState.
//
// That End-of-RIB comes after every route of its family cannot be seen in
// GoBGP, which records only that it came. `crates/ironbgpd/tests/replay_gate.rs`
// reads the messages themselves and checks the order.

/// GoBGP has our End-of-RIB for both families, and the session that carried it
/// goes on: a route originated afterwards arrives, and ironbgpd has
/// established `sessions` sessions and no more. GoBGP answers an UPDATE it
/// cannot read with a NOTIFICATION, which would end the session.
async fn end_of_rib_accepted(h: &mut Harness, sessions: usize) -> serde_json::Value {
    let timeout = Duration::from_secs(15);
    let at_gobgp = wait_for_gobgp_neighbor(
        &h.gobgpd_id,
        h.ironbgpd_ip.into(),
        "End-of-RIB for both families",
        timeout,
        |seen| gobgp_end_of_rib_received(seen, 1) && gobgp_end_of_rib_received(seen, 2),
    )
    .await;

    h.client
        .originate_route(gr_blackhole_params("203.0.113.0/24"))
        .await
        .expect("originate 203.0.113.0/24");
    wait_for_gobgp_rib_entry(&h.gobgpd_id, "203.0.113.0/24", timeout)
        .await
        .expect("nothing arrives after End-of-RIB");
    let established = container_logs_plain(&h.ironbgpd_id)
        .matches("session established")
        .count();
    assert_eq!(established, sessions, "the session was reset");
    at_gobgp
}

/// RFC 4724 §4: "The End-of-RIB marker MUST be sent by a BGP speaker to its
/// peer once it completes the initial routing update (including the case when
/// there is no update to send)". ironbgpd advertises the capability without
/// Graceful Restart too, with no family, as §4 recommends for that purpose.
/// With nothing to advertise we still send it, and GoBGP accepts it.
#[tokio::test]
async fn eor_on_empty_rib_does_not_cause_session_reset() {
    let mut h = Harness::new().await;

    let at_gobgp = end_of_rib_accepted(&mut h, 1).await;

    assert_eq!(
        gobgp_messages(&at_gobgp, "received", "update"),
        2,
        "the two End-of-RIBs and no route: {at_gobgp}"
    );
}

/// RFC 4724 §4 — a table is dumped, then End-of-RIB "once it completes the
/// initial routing update", and GoBGP accepts both.
///
/// The routes are originated while ironbgpd has no peer, so what GoBGP gets of
/// them is the initial dump. Their MEDs differ, so each needs an UPDATE of its
/// own (RFC 4271 §4.3: an UPDATE's attributes apply to all its routes).
#[tokio::test]
async fn eor_after_full_table_dump_does_not_cause_session_reset() {
    const DUMPED: [&str; 3] = ["192.0.2.0/26", "192.0.2.64/26", "192.0.2.128/26"];
    let mut h = Harness::new().await;
    h.client
        .remove_peer(h.peer.into())
        .await
        .expect("remove_peer");
    for (med, prefix) in (1..).zip(DUMPED) {
        h.client
            .originate_route(OriginateRouteParams {
                med: Some(med),
                ..gr_blackhole_params(prefix)
            })
            .await
            .expect("originate");
    }
    h.client
        .add_peer(AddPeerParams {
            address: h.peer.into(),
            remote_as: 65001,
            port: Some(GOBGPD_BGP_PORT),
            import_default: Some(true),
            export_default: Some(true),
            md5_password: None,
            originated_next_hop_v4: OriginatedNextHop::Rewrite,
            originated_next_hop_v6: OriginatedNextHop::Rewrite,
            advertisement_interval: None,
            max_prefixes_v4: None,
            max_prefixes_v6: None,
            max_prefixes_restart: None,
        })
        .await
        .expect("add_peer");
    wait_for_established(&mut h.client, h.peer, Duration::from_secs(30))
        .await
        .expect("the second session");

    let at_gobgp = end_of_rib_accepted(&mut h, 2).await;

    for prefix in DUMPED {
        assert_eq!(gobgp_paths(&h.gobgpd_id, prefix).len(), 1, "{prefix}");
    }
    assert_eq!(
        gobgp_messages(&at_gobgp, "received", "update"),
        5,
        "three routes and two End-of-RIBs: {at_gobgp}"
    );
}

/// RFC 4724 §2 receive-side — GoBGP sends us an IPv4 EOR after establishing
/// the session.  ironbgpd must detect it and expose `eor_ipv4_received = true`
/// in the management API.
///
/// GoBGP sends its EOR very quickly after Established (its RIB is empty at
/// session start), so we just need to allow a short settling window.
#[tokio::test]
async fn eor_ipv4_received_from_gobgp_is_recorded() {
    let h = Harness::new().await;

    // Give GoBGP a moment to send its EOR after the session reaches Established.
    // GoBGP sends EOR immediately after its initial dump (which is empty here),
    // so 2 s is more than enough; Established was already confirmed by Harness::new().
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let peer_state = loop {
        let p = h.client.clone().get_peer(h.peer.into()).await.unwrap();
        if p.eor_ipv4_received {
            break p;
        }
        if std::time::Instant::now() > deadline {
            break p;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    assert!(
        peer_state.eor_ipv4_received,
        "ironbgpd must record GoBGP's IPv4 EOR in PeerState (RFC 4724 §2 receive-side)"
    );
}

/// RFC 4724 §2 receive-side — After a route is announced by GoBGP and then
/// withdrawn, GoBGP still sends an EOR (it sent it right after Established).
/// This verifies that receiving routes before or after the EOR does not
/// corrupt the recorded EOR state.
#[tokio::test]
async fn eor_ipv4_received_persists_after_route_churn() {
    let mut h = Harness::new().await;

    // Announce then immediately withdraw so the daemon processes real UPDATEs.
    h.gobgp_announce("10.0.0.0/8", "192.0.2.1");
    wait_for_route(&mut h.client, "10.0.0.0/8", Duration::from_secs(10))
        .await
        .expect("route must appear before withdrawal test");
    h.gobgp_withdraw("10.0.0.0/8");

    // Poll for the EOR flag — it should have been set at Established time and
    // must remain set through the route churn.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let peer_state = loop {
        let p = h.client.clone().get_peer(h.peer.into()).await.unwrap();
        if p.eor_ipv4_received {
            break p;
        }
        if std::time::Instant::now() > deadline {
            break p;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    assert!(
        peer_state.eor_ipv4_received,
        "eor_ipv4_received must remain set after route announce/withdraw churn"
    );
}

// ── RFC 4724 §3 — GracefulRestart helper role ─────────────────────────────────
//
// Strategy: configure ironbgpd with graceful_restart_time = 30, originate a
// blackhole route via the management API, then stop the ironbgpd container
// to simulate an unclean restart.  GoBGP must hold the route as stale for the
// duration of the restart window.
//
// These tests verify the end-to-end protocol behavior — that the capability
// we advertise in OPEN actually causes GoBGP to retain our routes.

/// RFC 4724 §3 — After a GR-configured session reaches Established, the
/// management API must report the peer's `peer_gr_restart_time` matching our
/// configured `restart_time`.
///
/// This closes the loop between "we encode the capability" (unit-tested) and
/// "GoBGP parsed and reflected it back so we know negotiation succeeded".
#[tokio::test]
async fn gr_capability_negotiated_peer_gr_restart_time_reflects_config() {
    let h = Harness::new_gr(30).await;

    // Harness::new_gr already confirmed Established. Poll PeerState for the
    // peer_gr_restart_time field — it is set during on_established, which runs
    // synchronously with session establishment, so it should be available
    // immediately, but we allow a short window for any async lag.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let peer_state = loop {
        let p = h.client.clone().get_peer(h.peer.into()).await.unwrap();
        if p.peer_gr_restart_time > 0 {
            break p;
        }
        if std::time::Instant::now() > deadline {
            break p;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    // GoBGP is configured with restart-time = 120 in write_gobgp_config(), so it
    // sends restart_time=120 in its own OPEN when GR is negotiated.  The value
    // here is GoBGP's own advertisement, not a reflection of our 30 s.
    assert_eq!(
        peer_state.peer_gr_restart_time, 120,
        "peer_gr_restart_time must be GoBGP's configured restart_time (120 s); \
         confirms ironbgpd parsed GoBGP's GracefulRestart capability and stored it"
    );
}

/// RFC 4724 §3 — When `graceful_restart_time` is configured, GoBGP must keep
/// our originated routes in its RIB during the restart window after an unclean
/// session loss.
///
/// Sequence:
/// 1. ironbgpd originates 192.0.2.0/24 and GoBGP learns it.
/// 2. ironbgpd container is killed (SIGKILL — a crash: no NOTIFICATION).
/// 3. Immediately after the kill, GoBGP's RIB is polled — the route must still
///    be present as a stale entry.
/// 4. After the restart window expires (30 s), the route must be gone.
///
/// SIGKILL, not SIGTERM: since issue #233 SIGTERM is a coordinated shutdown
/// that sends a Cease NOTIFICATION, after which "the normal BGP procedures
/// MUST be followed" (RFC 4724 §4) — see
/// [`sigterm_shutdown_has_a_gr_helper_drop_our_routes_at_once`].
#[tokio::test]
async fn gr_helper_gobgp_holds_routes_during_restart_window() {
    let h = Harness::new_gr(30).await;

    // Originate a route via the management API so ironbgpd advertises it to GoBGP.
    h.client
        .clone()
        .originate_route(gr_blackhole_params("192.0.2.0/24"))
        .await
        .expect("originate 192.0.2.0/24");

    // Wait for GoBGP to learn the route from ironbgpd.
    wait_for_gobgp_rib_entry(&h.gobgpd_id, "192.0.2.0/24", Duration::from_secs(15))
        .await
        .expect("GoBGP did not receive 192.0.2.0/24 from ironbgpd within 15 s");

    // Kill ironbgpd — `docker kill` sends SIGKILL, so no BGP NOTIFICATION
    // is sent: an unclean session loss from GoBGP's perspective.
    Command::new("docker")
        .args(["kill", &h.ironbgpd_id])
        .status()
        .expect("docker kill ironbgpd");

    // Poll GoBGP's RIB for up to 20 s — the route must remain present throughout
    // the restart window.  We check repeatedly rather than sleeping once so the
    // test fails fast if GoBGP incorrectly withdraws the route early.
    //
    // Note: we are asserting the INVARIANT "route is still present" for the full
    // poll window, not just at a single point in time.  Any disappearance is a
    // failure.
    let stale_check_deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let out = Command::new("docker")
            .args(["exec", &h.gobgpd_id, "gobgp", "global", "rib"])
            .output()
            .expect("gobgp global rib");
        let rib_text = String::from_utf8_lossy(&out.stdout);
        assert!(
            rib_text.contains("192.0.2.0/24"),
            "GoBGP withdrew 192.0.2.0/24 before the 30 s GR restart window expired; \
             actual RIB:\n{rib_text}"
        );
        if std::time::Instant::now() >= stale_check_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // After the restart window expires, GoBGP must withdraw the stale route.
    // We wait up to restart_time + 10 s for GoBGP to clean up.
    wait_for_gobgp_rib_withdrawn(&h.gobgpd_id, "192.0.2.0/24", Duration::from_secs(45))
        .await
        .expect("GoBGP must withdraw 192.0.2.0/24 after the 30 s GR restart window expires");
}

/// Issue #233 / PR #349 — SIGTERM is a coordinated shutdown: ironbgpd
/// sends Cease / Administrative Shutdown (RFC 4486 §4), inside a Hard Reset
/// when the RFC 8538 "N" bit was exchanged, before it closes the connection.
///
/// RFC 4724 §4: "the normal BGP procedures MUST be followed when the TCP
/// session terminates due to the sending or receiving of a BGP NOTIFICATION
/// message", and RFC 8538 §3.2: on a Hard Reset "the speaker MUST terminate
/// the BGP session following the standard procedures in [RFC4271]". Either
/// way the GR helper deletes our routes at once instead of keeping them stale
/// for the 30 s restart window — which it can only do if the NOTIFICATION
/// reached it before the process exited.
#[tokio::test]
async fn sigterm_shutdown_has_a_gr_helper_drop_our_routes_at_once() {
    let h = Harness::new_gr(30).await;

    h.client
        .clone()
        .originate_route(gr_blackhole_params("192.0.2.0/24"))
        .await
        .expect("originate 192.0.2.0/24");
    wait_for_gobgp_rib_entry(&h.gobgpd_id, "192.0.2.0/24", Duration::from_secs(15))
        .await
        .expect("GoBGP did not receive 192.0.2.0/24 from ironbgpd within 15 s");

    // Without a negotiated Graceful Restart GoBGP would drop the route on any
    // connection loss, and its withdrawal would prove nothing about the
    // NOTIFICATION. RFC 4724 §4.2: the Receiving Speaker "MUST retain the
    // routes received from the peer for all the address families that were
    // previously received in the Graceful Restart Capability".
    let neighbor = Command::new("docker")
        .args([
            "exec",
            &h.gobgpd_id,
            "gobgp",
            "neighbor",
            &h.ironbgpd_ip.to_string(),
            "-j",
        ])
        .output()
        .expect("docker exec gobgp neighbor -j");
    assert!(
        neighbor.status.success(),
        "gobgp neighbor -j failed: {}",
        String::from_utf8_lossy(&neighbor.stderr)
    );
    gobgp_gr_negotiated_for_ipv4_unicast(&String::from_utf8_lossy(&neighbor.stdout))
        .expect("Graceful Restart must be negotiated for this test to mean anything");

    // SIGTERM, with more time than the default 5 s shutdown deadline. The
    // withdrawal is timed from here, not from when `docker stop` returns.
    let trigger = tokio::time::Instant::now();
    let stopped = Command::new("docker")
        .args(["stop", "--time=10", &h.ironbgpd_id])
        .status()
        .expect("docker stop ironbgpd");
    assert!(stopped.success(), "docker stop ironbgpd failed: {stopped}");

    // Half the 30 s restart window from the SIGTERM: GoBGP's stale-route
    // timer cannot explain it, only the NOTIFICATION. GoBGP must stay
    // observable throughout; a failed observation fails the test.
    wait_for_gobgp_rib_withdrawn_by(
        &h.gobgpd_id,
        "192.0.2.0/24",
        trigger + Duration::from_secs(15),
    )
    .await
    .expect(
        "GoBGP kept 192.0.2.0/24 for 15 s after a SIGTERM shutdown, or could not be \
         observed; the Cease NOTIFICATION did not reach it before ironbgpd exited",
    );
}

/// RFC 4724 §4.2 has a peer retain our routes only "for all the address families
/// that were previously received in the Graceful Restart Capability". Without
/// `graceful_restart_time` ours names none, so when the session is lost GoBGP
/// drops our routes, although it would itself do Graceful Restart.
///
/// SIGKILL, so no NOTIFICATION explains it: after one GoBGP drops the routes
/// with Graceful Restart too. With the families named GoBGP keeps them for the
/// whole restart time after the same SIGKILL, as
/// [`gr_helper_gobgp_holds_routes_during_restart_window`] shows over 20 s.
#[tokio::test]
async fn no_gr_gobgp_drops_our_routes_when_the_session_is_lost() {
    // Default Harness — no graceful_restart_time configured.
    let h = Harness::new().await;

    h.client
        .clone()
        .originate_route(gr_blackhole_params("192.0.2.0/24"))
        .await
        .expect("originate 192.0.2.0/24");
    wait_for_gobgp_rib_entry(&h.gobgpd_id, "192.0.2.0/24", Duration::from_secs(15))
        .await
        .expect("GoBGP did not receive 192.0.2.0/24 from ironbgpd within 15 s");
    // The capability is there for End-of-RIB (RFC 4724 §4), with no family in it
    // and a Restart Time of 0, which GoBGP leaves out.
    let at_gobgp = gobgp_neighbor(&h.gobgpd_id, h.ironbgpd_ip.into());
    let capabilities = at_gobgp["state"]["remote_cap"].as_array().expect("a list");
    let restart: Vec<_> = capabilities
        .iter()
        .filter_map(|cap| cap["Cap"].get("GracefulRestart"))
        .collect();
    assert_eq!(restart, [&serde_json::json!({})], "{at_gobgp}");

    let killed_at = tokio::time::Instant::now();
    let killed = Command::new("docker")
        .args(["kill", &h.ironbgpd_id])
        .status()
        .expect("docker kill ironbgpd");
    assert!(killed.success(), "docker kill ironbgpd failed: {killed}");

    wait_for_gobgp_rib_withdrawn_by(
        &h.gobgpd_id,
        "192.0.2.0/24",
        killed_at + Duration::from_secs(15),
    )
    .await
    .expect("GoBGP must drop 192.0.2.0/24 when a session without Graceful Restart is lost");
}

/// The Restart State bit of our OPEN, as GoBGP received it.
/// RFC 4724 §3: "The most significant bit is defined as the Restart State (R)
/// bit". RFC 8538 §2: the second is "N", which ironbgpd always sets with
/// `graceful_restart_time`, so the flags are never absent here.
const R_BIT: u64 = 8;
const N_BIT: u64 = 4;

/// RFC 4724 §3 — R is set when the speaker has restarted: `restarting = true`.
#[tokio::test]
async fn gr_r_bit_set_in_open_when_restarting() {
    let h = Harness::new_gr_restarting(120).await;

    let at_gobgp = gobgp_neighbor(&h.gobgpd_id, h.ironbgpd_ip.into());

    let flags = gobgp_received_restart_flags(&at_gobgp);
    assert_eq!(flags, Some(R_BIT | N_BIT), "{at_gobgp}");
    assert_eq!(
        at_gobgp["graceful_restart"]["peer_restart_time"], 120,
        "{at_gobgp}"
    );
}

/// RFC 4724 §4.2 — the "Restart State" bit "MUST NOT be set unless the
/// Receiving Speaker has restarted": not without `restarting = true`.
#[tokio::test]
async fn gr_r_bit_not_set_in_open_when_not_restarting() {
    let h = Harness::new_gr(120).await; // graceful_restart_time set, but restarting=false

    let at_gobgp = gobgp_neighbor(&h.gobgpd_id, h.ironbgpd_ip.into());

    let flags = gobgp_received_restart_flags(&at_gobgp);
    assert_eq!(flags, Some(N_BIT), "{at_gobgp}");
}
