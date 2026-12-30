//! End-to-end session tests against FRRouting (FRR).
//!
//! FRR is the most widely deployed open-source BGP implementation.  It
//! enforces RFC 4271 more strictly than GoBGP — in particular it validates
//! OPEN capability negotiation and rejects malformed attributes that GoBGP
//! silently accepts.  Passing these tests alongside the GoBGP and BIRD suites
//! gives confidence that ironbgpd's handshake is broadly correct.
//!
//! RFC 4271 §8 — BGP finite state machine.
//! RFC 4724 §3 — Restart State (R) bit verification.

use std::{process::Command, time::Duration};

use ironbgp_client::{
    DaemonClient,
    types::{PeerType, SessionState},
};
use ironbgp_e2e::{FrrHarness, wait_for_established, wait_for_frr_gr_rbit};

/// RFC 4271 §8 — FSM must reach Established with FRR.
///
/// FRR performs strict capability negotiation; reaching Established here
/// confirms ironbgpd's OPEN exchange is RFC-correct with a second
/// independent implementation.
#[tokio::test]
async fn frr_session_reaches_established() {
    let h = FrrHarness::new().await;
    let peer = h.client.clone().get_peer(h.frr_ip.into()).await.unwrap();

    assert_eq!(
        peer.session_state,
        SessionState::Established,
        "session must be Established after harness setup"
    );
}

/// The harness must not start ironbgpd while FRR still refuses its neighbors.
///
/// After bgpd reads its configuration it accepts a neighbor's connection and
/// closes it at once, until its post-configuration hold ends (1 s by default).
/// FRR is passive here, so ironbgpd's dial is the only way in, and RFC 4271
/// §8.2.2 sends a dial lost in `OpenSent` to Active with the ConnectRetryTimer
/// restarted: 120 s by default (§10), past the harness's 30 s wait. When the
/// image was healthy as soon as bgpd answered `vtysh`, FRR tests failed
/// whenever ironbgpd started inside that hold (#253). Holding for longer makes
/// that certain rather than a matter of milliseconds.
#[tokio::test]
async fn frr_is_not_healthy_while_it_still_refuses_its_neighbors() {
    const HOLD_SECS: u16 = 12;
    let (h, healthy_after) = FrrHarness::with_neighbors_held_at_startup(HOLD_SECS).await;
    let peer = h.client.clone().get_peer(h.frr_ip.into()).await.unwrap();
    assert_eq!(peer.session_state, SessionState::Established);
    // The precondition: FRR did hold for longer than its default. bgpd rounds
    // what is left of the timer down to whole seconds, hence the margin. Only
    // a lower bound, so a slow host cannot fail it.
    assert!(
        healthy_after >= Duration::from_secs(u64::from(HOLD_SECS) / 2),
        "FRR was healthy after {healthy_after:?}: its neighbors were not held for {HOLD_SECS} s"
    );
}

/// Peer state must expose the correct AS numbers and eBGP peer type.
#[tokio::test]
async fn frr_peer_state_fields_correct() {
    let h = FrrHarness::new().await;
    let peer = h.client.clone().get_peer(h.frr_ip.into()).await.unwrap();

    assert_eq!(peer.remote_as, 65001, "FRR is configured with AS 65001");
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
}

/// `list_peers` must include the FRR peer with state Established.
#[tokio::test]
async fn frr_list_peers_includes_frr_peer() {
    let h = FrrHarness::new().await;
    let peers = h.client.clone().list_peers().await.unwrap();

    assert_eq!(peers.len(), 1, "exactly one peer configured");
    assert_eq!(
        peers[0].session_state,
        SessionState::Established,
        "FRR peer must be Established"
    );
}

// ── RFC 4724 §3 — Restart State (R) bit ──────────────────────────────────────

/// RFC 4724 §3 — When `restarting = true` is set, ironbgpd must set the
/// Restart State (R) bit in its GracefulRestart capability OPEN parameter.
///
/// FRR exposes the received R-bit in `show bgp neighbors <addr> json`
/// as `gracefulRestartInfo.rBit`, making it the most direct external proof
/// that the R-bit encoding is correct.  (GoBGP's `peer_restarting` field is
/// only set transiently and is cleared before polling is practical.)
///
/// This test passes `restarting = true` + `graceful_restart_time = 120` to
/// ironbgpd, starts it against an FRR peer configured with
/// `neighbor X graceful-restart`, and asserts FRR sees `rBit: true`.
#[tokio::test]
async fn frr_gr_r_bit_set_in_open_when_restarting() {
    let h = FrrHarness::new_gr_restarting(120).await;
    let ironbgp_ip = h.ironbgpd_ip.to_string();

    // FRR: `show bgp neighbors <addr> json`
    // gracefulRestartInfo.rBit = true iff peer sent R=1 in its OPEN.
    //
    // ironbgpd reporting the session Established doesn't guarantee FRR has
    // finished updating its own internal gracefulRestartInfo yet, so poll
    // rather than checking once.
    wait_for_frr_gr_rbit(&h.frr_id, &ironbgp_ip, true, Duration::from_secs(10))
        .await
        .expect(
            "FRR must see rBit=true in gracefulRestartInfo when ironbgpd sends R=1 in OPEN \
             (restarting=true, graceful_restart_time=120)",
        );
}

/// RFC 4724 §4.2 — Once this process has had an Established session with the
/// peer, the R-bit is cleared in every later OPEN: a reconnection within the
/// process is not a restart ("MUST NOT be set unless the Receiving Speaker has
/// restarted").
///
/// Mechanism under test: when it spawns the session, ironbgpd also gives it
/// a second capability set (`SessionHandle::set_reconnect_capabilities`), which
/// the session sends in every OPEN after it has first been Established. That
/// set always has R=0 (`LocalRestartBits::RE_ESTABLISHING`; RFC 4724 §4.2), so
/// the reconnect OPEN carries R=0. Time does not clear it: since #531 there is
/// no restart window, and a first OPEN sent after `graceful_restart_time` still
/// has R=1 (RFC 4724 §4.1). The wait below only shows that the reconnection,
/// not the clock, is what clears it.
///
/// Sequence:
/// 1. Start with `restarting=true`, `graceful_restart_time=5` — FRR sees rBit=true.
/// 2. Wait 7 s, past the Restart Time.
/// 3. FRR resets the session via `clear bgp <addr>` (sends NOTIFICATION+CEASE).
/// 4. ironbgpd: Terminated → ConnectRetry → reconnect with the reconnect set (R=0).
/// 5. Assert FRR sees rBit=false on the new session.
#[tokio::test]
async fn frr_gr_r_bit_cleared_on_a_reconnection() {
    let h = FrrHarness::new_gr_restarting(5).await;
    let ironbgp_ip = h.ironbgpd_ip.to_string();

    // Phase 1: confirm rBit=true on the initial OPEN.
    let out = Command::new("docker")
        .args([
            "exec",
            &h.frr_id,
            "vtysh",
            "-c",
            &format!("show bgp neighbors {ironbgp_ip} json"),
        ])
        .output()
        .expect("vtysh show bgp neighbors json (initial)");
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(
        json.contains(r#""rBit": true"#) || json.contains(r#""rBit":true"#),
        "initial OPEN must have rBit=true;\nactual:\n{json}"
    );

    // Phase 2: wait past the 5 s Restart Time.
    tokio::time::sleep(Duration::from_secs(7)).await;

    // Phase 3: reset the session from FRR's side.  FRR sends NOTIFICATION+CEASE;
    // ironbgpd receives it and fires Terminated; its next OPEN uses the
    // reconnect capability set (R=0).
    Command::new("docker")
        .args([
            "exec",
            &h.frr_id,
            "vtysh",
            "-c",
            &format!("clear bgp {ironbgp_ip}"),
        ])
        .status()
        .expect("clear bgp session");

    // Give ironbgpd a moment to process the disconnect before polling.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // Phase 4: wait for re-establishment.  ironbgpd's ConnectRetry timer is
    // 120 s; after a NOTIFICATION the session won't retry until that fires.
    let mut client = h.client.clone();
    wait_for_established(&mut client, h.frr_ip, Duration::from_secs(135))
        .await
        .expect("session did not re-establish within 135 s after the reset");

    // Phase 5: rBit must be false — a reconnection within the process.
    let out = Command::new("docker")
        .args([
            "exec",
            &h.frr_id,
            "vtysh",
            "-c",
            &format!("show bgp neighbors {ironbgp_ip} json"),
        ])
        .output()
        .expect("vtysh show bgp neighbors json (after reconnect)");
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(
        !json.contains(r#""rBit": true"#) && !json.contains(r#""rBit":true"#),
        "rBit must be false on a reconnection within the process — the reconnect \
         capability set must have cleared R in the reconnect OPEN;\nactual:\n{json}"
    );
}
