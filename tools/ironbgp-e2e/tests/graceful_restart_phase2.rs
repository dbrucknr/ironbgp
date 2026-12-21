//! End-to-end tests for RFC 4724 Phase 2 — ironbgpd as GR helper.
//!
//! These tests exercise the case where a GR-capable **peer** disconnects
//! uncleanly and ironbgpd is expected to hold the peer's routes in its
//! Loc-RIB for the duration of the peer's advertised restart window.
//!
//! RFC 4724 §4.2 requirements tested:
//!   - Unclean TCP drop → routes held for peer's restart_time
//!   - Window expiry → stale routes flushed from Loc-RIB
//!   - End-of-RIB after a restart → routes not re-announced are removed
//!   - Clean disconnect (NOTIFICATION) → routes flushed immediately
//!
//! The Forwarding State bit rules at re-establishment are in
//! `graceful_restart_reconnect.rs`.
//!
//! RFC 8538 requirements tested:
//!   - N-bit negotiated on both sides + GoBGP HardReset → GR window bypassed (immediate flush)
//!   - N-bit negotiated on both sides + FRR non-HardReset CEASE → GR window opens
//!   - N-bit negotiated on both sides + `RemovePeer` → GoBGP drops our routes
//!
//! And ironbgpd's own stop, seen from GoBGP (issue #340): `retain` leaves a
//! Graceful Restart peer holding our routes stale with or without the N bit
//! (without it, by closing with no NOTIFICATION); `withdraw` makes it drop
//! them.

use std::{process::Command, time::Duration};

use ironbgp_client::{
    DaemonClient,
    types::{Origin, OriginateRouteParams},
};
use ironbgp_e2e::{
    FrrHarness, GR_DROPPED_PREFIX, GR_KEPT_PREFIX, GrReconnectHarness, Harness, docker_output,
    gobgp_neighbor, gobgp_received_restart_flags, wait_for_gobgp_rib_entry,
    wait_for_gobgp_rib_withdrawn, wait_for_log_lines, wait_for_route, wait_for_route_withdrawn,
};

/// RFC 4724 §4.2 — when a GR-capable peer disconnects via unclean TCP
/// failure (SIGKILL, no NOTIFICATION), ironbgpd must retain the peer's
/// routes in the Loc-RIB for the duration of the peer's advertised
/// `restart_time`.
///
/// Sequence:
/// 1. GoBGP announces 203.0.113.0/24 and ironbgpd installs it.
/// 2. GoBGP container is killed with SIGKILL (no BGP NOTIFICATION).
/// 3. Immediately after the kill, the route must still be present —
///    ironbgpd recognised GoBGP as GR-capable and opened a restart window.
/// 4. After the restart window expires, the route must be withdrawn.
///
/// GoBGP is configured with `restart-time = 10` so the window expires in 10 s,
/// keeping the total test duration under 30 s.
#[tokio::test]
async fn gr_phase2_routes_held_during_restart_window_then_flushed_on_expiry() {
    let mut h = Harness::new_gr_peer(10).await;

    h.gobgp_announce("203.0.113.0/24", "10.0.0.1");
    wait_for_route(&mut h.client, "203.0.113.0/24", Duration::from_secs(10))
        .await
        .expect("203.0.113.0/24 did not appear in Loc-RIB within 10 s");

    // Kill GoBGP with SIGKILL — no BGP NOTIFICATION is sent.
    // `docker kill` sends SIGKILL unconditionally (unlike `docker stop --time=0`
    // which is deprecated on newer Docker versions and may send SIGTERM instead,
    // causing GoBGP to send a CEASE NOTIFICATION before exiting).
    // The kernel closes the TCP socket with a RST, which ironbgpd sees as
    // an unclean termination.  Because GoBGP advertised restart_time=10,
    // ironbgpd must open a 10 s GR window and keep the route.
    Command::new("docker")
        .args(["kill", &h.gobgpd_id])
        .status()
        .expect("docker kill (SIGKILL) gobgpd");

    // Route must still be present immediately after the kill.
    wait_for_route(&mut h.client, "203.0.113.0/24", Duration::from_secs(5))
        .await
        .expect(
            "203.0.113.0/24 was flushed immediately after unclean disconnect; \
             expected ironbgpd to open a 10 s GR window and hold the route",
        );

    // After the restart window expires the route must be gone.
    // Allow 20 s: 10 s window + generous buffer for processing lag.
    wait_for_route_withdrawn(&mut h.client, "203.0.113.0/24", Duration::from_secs(20))
        .await
        .expect("203.0.113.0/24 was not withdrawn after the 10 s GR restart window expired");
}

/// RFC 4724 §4.2 — after a peer restarts and re-announces only a subset of its
/// routes: "Once the End-of-RIB marker for an address family is received from
/// the peer, it MUST immediately remove any routes from the peer that are still
/// marked as stale for that address family."
///
/// The peer is a real FRR with `preserve-fw-state`, so its new OPEN sets the
/// Forwarding State bit and the stale routes outlive re-establishment. (GoBGP
/// does not set it when it reconnects; see `graceful_restart_reconnect.rs`.)
///
/// Sequence:
/// 1. FRR announces R1 and R2.
/// 2. R2 is removed from FRR's startup configuration only, then `bgpd` is
///    killed with SIGKILL. The session is lost; both routes are held as stale.
/// 3. `watchfrr` starts a new `bgpd`, which announces R1 and End-of-RIB.
/// 4. ironbgpd must have kept both at re-establishment, then removed R2 by
///    the End-of-RIB sweep. FRR never withdraws it: the new `bgpd` has never
///    heard of it.
#[tokio::test]
async fn gr_phase2_eor_prunes_stale_routes_not_refreshed_by_peer() {
    let mut h = GrReconnectHarness::restartable_frr(true).await;
    for prefix in [GR_KEPT_PREFIX, GR_DROPPED_PREFIX] {
        wait_for_route(&mut h.client, prefix, Duration::from_secs(10))
            .await
            .expect("route did not appear in Loc-RIB before the restart");
    }

    h.frr_forget_network(GR_DROPPED_PREFIX);
    h.frr_kill_bgpd();

    h.wait_for_session_loss().await;
    for prefix in [GR_KEPT_PREFIX, GR_DROPPED_PREFIX] {
        wait_for_route(&mut h.client, prefix, Duration::from_secs(2))
            .await
            .expect("stale route was not held while the session was down");
    }

    let verdict = h.wait_for_reestablishment().await;
    assert!(
        verdict.contains("held_v4=2") && verdict.contains("ipv4=KeepUntilEndOfRib"),
        "FRR preserved forwarding, so both stale routes must outlive re-establishment: {verdict}"
    );

    wait_for_log_lines(
        &h.ironbgpd_id,
        "withdrawing 1 stale NLRI(s) not refreshed by peer",
        1,
        Duration::from_secs(20),
    )
    .await
    .expect("End-of-RIB did not sweep exactly the one route FRR did not re-announce");
    wait_for_route_withdrawn(&mut h.client, GR_DROPPED_PREFIX, Duration::from_secs(5))
        .await
        .expect("the route FRR did not re-announce is still in the Loc-RIB");
    wait_for_route(&mut h.client, GR_KEPT_PREFIX, Duration::from_secs(5))
        .await
        .expect("the re-announced route did not survive End-of-RIB");
}

/// The Restart Time of a peer whose routes must go at once: if ironbgpd opened
/// the restart window instead, they would stay for this long, far beyond
/// [`FLUSHED_WITHIN`].
const LONG_RESTART: u16 = 120;
const FLUSHED_WITHIN: Duration = Duration::from_secs(15);

/// GoBGP announces `prefix`, then shuts the session down with a Cease of
/// `error_subcode`, and ironbgpd flushes the route without a restart window.
///
/// `gobgp neighbor ADDR shutdown`, not `docker stop`: on SIGTERM GoBGP logs
/// "sent notification" but now and then closes the connection before the
/// NOTIFICATION is written. A capture showed its FIN right after the last
/// UPDATE in 4 of 24 runs under load; ironbgpd then rightly saw a session
/// lost without a NOTIFICATION, and kept the routes for the restart time.
async fn flushed_after_gobgp_shuts_down(mut h: Harness, prefix: &str, error_subcode: u8) {
    h.gobgp_announce(prefix, "10.0.0.1");
    wait_for_route(&mut h.client, prefix, Duration::from_secs(10))
        .await
        .expect("the route did not appear in the Loc-RIB within 10 s");
    let peer = h.client.get_peer(h.peer.into()).await.expect("get_peer");
    assert_eq!(
        peer.peer_gr_restart_time,
        u32::from(LONG_RESTART),
        "without Graceful Restart every session loss flushes"
    );

    let stopped_at = tokio::time::Instant::now();
    let daemon = h.ironbgpd_ip.to_string();
    let stopped = Command::new("docker")
        .args([
            "exec",
            &h.gobgpd_id,
            "gobgp",
            "neighbor",
            &daemon,
            "shutdown",
        ])
        .status()
        .expect("gobgp neighbor shutdown");
    assert!(
        stopped.success(),
        "gobgp neighbor shutdown failed: {stopped}"
    );

    let left = (stopped_at + FLUSHED_WITHIN) - tokio::time::Instant::now();
    wait_for_route_withdrawn(&mut h.client, prefix, left)
        .await
        .expect("ironbgpd kept the route of a peer that closed with this NOTIFICATION");
    // Not another kind of loss: the NOTIFICATION this test is about.
    let expected = format!("error_code=6 error_subcode={error_subcode}");
    wait_for_log_lines(&h.ironbgpd_id, &expected, 1, Duration::from_secs(5))
        .await
        .expect("the session did not end with the expected Cease");
}

/// RFC 4724 §4 — "the normal BGP procedures MUST be followed when the TCP
/// session terminates due to the sending or receiving of a BGP NOTIFICATION
/// message": no restart window, although the peer does Graceful Restart.
///
/// GoBGP shuts the session down with Cease / Administrative Shutdown (RFC 4486
/// §4, subcode 2). The "N" bit, which would change the rule (RFC 8538 §4), is set by neither side:
/// ironbgpd has no `graceful_restart_time` here, GoBGP no
/// `notification-enabled`.
#[tokio::test]
async fn gr_phase2_clean_disconnect_flushes_routes_immediately() {
    let h = Harness::new_gr_peer(LONG_RESTART).await;
    flushed_after_gobgp_shuts_down(h, "203.0.113.1/32", 2).await;
}

/// RFC 8538 §3.2 — on a Hard Reset "the speaker MUST terminate the BGP session
/// following the standard procedures in [RFC4271]", so without a restart
/// window, even with the "N" bit exchanged.
///
/// With "N" exchanged, GoBGP sends its Administrative Shutdown inside a Cease /
/// Hard Reset (subcode 9, RFC 8538 §3.1; §5.1 lists Hard Reset for
/// Administrative Shutdown). Any other NOTIFICATION would open the window (§4): the unit tests and
/// `ironbgpd`'s `tests/gr_notification.rs` (the real binary against a scripted
/// peer) cover that, as no container peer sends one when it shuts down. See
/// `gr_phase2_frr_stop_without_notification_opens_gr_window`.
#[tokio::test]
async fn gr_phase2_rfc8538_hard_reset_bypasses_gr_window() {
    let h = Harness::new_rfc8538_gr(LONG_RESTART).await;
    let at_gobgp = gobgp_neighbor(&h.gobgpd_id, h.ironbgpd_ip.into());
    assert_eq!(
        gobgp_received_restart_flags(&at_gobgp),
        Some(4),
        "GoBGP did not receive the \"N\" bit: {at_gobgp}"
    );
    flushed_after_gobgp_shuts_down(h, "203.0.113.3/32", 9).await;
}

/// RFC 4724 §4.2 with the RFC 8538 "N" bit exchanged — end-to-end check that
/// ironbgpd opens a GR window and holds routes when FRR is stopped.
///
/// FRR 10.7.1 sends **no NOTIFICATION** on `docker stop`: a capture of the
/// session (2026-12-02) shows only a TCP FIN after the last KEEPALIVE, and
/// ironbgpd logs "session terminated uncleanly". So this test exercises
/// the TCP-loss path, which retains routes under RFC 4724 alone, with the N
/// bit negotiated on both sides. It does **not** exercise RFC 8538 §4's
/// non-Hard-Reset NOTIFICATION path; that is covered by the `test_rfc8538`
/// unit tests in `ironbgpd`, which inject `NotificationMessage` values into
/// `on_terminated`, and by `ironbgpd`'s `tests/gr_notification.rs`, which
/// sends one to the real binary.
///
/// Sequence:
/// 1. FRR and ironbgpd both have N-bit + restart_time=10 in their OPEN.
/// 2. FRR announces 203.0.113.4/32.
/// 3. `docker stop` → FRR closes the TCP connection without a NOTIFICATION.
///    ironbgpd opens a 10 s GR window and retains the route.
/// 4. Route must still be present immediately after the stop.
/// 5. After the window expires the route must be flushed.
#[tokio::test]
async fn gr_phase2_frr_stop_without_notification_opens_gr_window() {
    let mut h = FrrHarness::new_rfc8538_gr(&["203.0.113.4/32"], 10).await;

    wait_for_route(&mut h.client, "203.0.113.4/32", Duration::from_secs(10))
        .await
        .expect("203.0.113.4/32 did not appear in Loc-RIB within 10 s");

    // docker stop → FRR closes TCP without a NOTIFICATION (captured on
    // 10.7.1). The session was GR-capable, so ironbgpd MUST retain the
    // route for the 10 s restart time (RFC 4724 §4.2).
    Command::new("docker")
        .args(["stop", &h.frr_id])
        .status()
        .expect("docker stop frr");

    // Route must still be present — GR window is open.
    wait_for_route(&mut h.client, "203.0.113.4/32", Duration::from_secs(5))
        .await
        .expect(
            "203.0.113.4/32 was flushed immediately after FRR stopped; \
             RFC 4724 §4.2 requires the routes of a GR-capable peer to be retained",
        );

    // After the 10 s restart window expires the route must be gone.
    wait_for_route_withdrawn(&mut h.client, "203.0.113.4/32", Duration::from_secs(20))
        .await
        .expect("203.0.113.4/32 was not flushed after the 10 s GR restart window expired");
}

/// RFC 8538 §3.1 and §5.2, our side as sender (issue #217): removing a peer
/// that exchanged the "N" bit sends a Hard Reset, so the peer drops our routes
/// at once. Any other NOTIFICATION would have it retain them for our restart
/// time (§4), which is set far longer than this test waits.
#[tokio::test]
async fn gr_phase2_rfc8538_remove_peer_makes_gobgp_drop_our_route() {
    const PREFIX: &str = "198.51.100.0/24";
    let mut h = Harness::new_rfc8538_gr(120).await;

    h.client
        .originate_route(OriginateRouteParams {
            prefix: PREFIX.to_owned(),
            next_hop: "10.0.0.1".parse().unwrap(),
            origin: Origin::Igp,
            communities: vec![],
            large_communities: vec![],
            extended_communities: vec![],
            local_pref: None,
            med: None,
            next_hop_requirement: ironbgp_client::types::NextHopRequirement::default(),
        })
        .await
        .expect("originate_route failed");
    wait_for_gobgp_rib_entry(&h.gobgpd_id, PREFIX, Duration::from_secs(10))
        .await
        .expect("GoBGP never received the route");

    h.client
        .remove_peer(h.peer.into())
        .await
        .expect("remove_peer failed");

    wait_for_gobgp_rib_withdrawn(&h.gobgpd_id, PREFIX, Duration::from_secs(15))
        .await
        .expect("GoBGP retained our route after the peer was removed");
}

// ── Our shutdown, as a Graceful Restart peer sees it (issue #340) ───────────

/// What GoBGP holds for `prefix`: `None` if nothing, else whether every path
/// is marked stale. From `gobgp global rib -j`, a map from prefix to its paths,
/// each with a `stale` flag (`pkg/apiutil` `Path`). An observation that cannot
/// be read is an error, not an answer.
fn gobgp_stale(container_id: &str, prefix: &str) -> Result<Option<bool>, String> {
    let out = Command::new("docker")
        .args(["exec", container_id, "gobgp", "global", "rib", "-j"])
        .output()
        .map_err(|e| format!("docker exec: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "gobgp global rib failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let rib: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("{e}: {}", String::from_utf8_lossy(&out.stdout)))?;
    let Some(paths) = rib.get(prefix) else {
        return Ok(None);
    };
    let paths = paths
        .as_array()
        .or_else(|| paths.get("paths").and_then(serde_json::Value::as_array))
        .ok_or_else(|| format!("no paths for {prefix}: {paths}"))?;
    Ok(Some(paths.iter().all(|path| {
        path.get("stale").and_then(serde_json::Value::as_bool) == Some(true)
    })))
}

const RETAINED: &str = "198.51.100.0/24";

/// A harness whose daemon originates [`RETAINED`] and GoBGP has learned it.
async fn originated(restart_secs: u16, shutdown_mode: &'static str, peer_n_bit: bool) -> Harness {
    let h = Harness::new_gr_shutdown(restart_secs, shutdown_mode, peer_n_bit).await;
    h.client
        .clone()
        .originate_route(OriginateRouteParams {
            prefix: RETAINED.to_owned(),
            next_hop: "10.0.0.1".parse().unwrap(),
            origin: Origin::Igp,
            communities: vec![],
            large_communities: vec![],
            extended_communities: vec![],
            local_pref: None,
            med: None,
            next_hop_requirement: ironbgp_client::types::NextHopRequirement::default(),
        })
        .await
        .expect("originate_route failed");
    wait_for_gobgp_rib_entry(&h.gobgpd_id, RETAINED, Duration::from_secs(10))
        .await
        .expect("GoBGP never received the route");
    assert_eq!(gobgp_stale(&h.gobgpd_id, RETAINED), Ok(Some(false)));
    h
}

/// SIGTERM to ironbgpd, and the wait for it to exit.
fn stop_ironbgpd(h: &Harness) {
    let status = Command::new("docker")
        .args(["stop", "-t", "10", &h.ironbgpd_id])
        .status()
        .expect("docker stop ironbgpd");
    assert!(status.success(), "docker stop failed: {status}");
}

/// Issue #340, the proof: `shutdown_mode = "retain"`, Graceful Restart
/// negotiated, **no** RFC 8538 "N" bit (GoBGP's `notification-enabled` off).
///
/// RFC 4724 §4: "the normal BGP procedures MUST be followed when the TCP
/// session terminates due to the sending or receiving of a BGP NOTIFICATION
/// message", so any Cease would have GoBGP drop the route. §4.2: "When the
/// Receiving Speaker detects termination of the TCP session for a BGP session
/// with a peer that has advertised the Graceful Restart Capability, it MUST
/// retain the routes received from the peer ... and MUST mark them as stale
/// routing information." So ironbgpd closes the connection without a
/// NOTIFICATION (shown on the wire by `crates/ironbgpd/tests/shutdown.rs`), and
/// GoBGP keeps the route, stale, while ironbgpd is gone.
/// The Restart Time (120 s) is far longer than the test watches.
///
/// Before #340 `retain` sent a Cease here and GoBGP flushed the route: this
/// test fails on that code.
#[tokio::test]
async fn retain_shutdown_leaves_a_graceful_restart_peer_without_n_holding_our_routes_stale() {
    let h = originated(120, "retain", false).await;

    stop_ironbgpd(&h);

    // Long enough for a flush to have shown, several times over.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        gobgp_stale(&h.gobgpd_id, RETAINED),
        Ok(Some(true)),
        "GoBGP should hold our route as stale after the stop"
    );
    let state = docker_output(&h.gobgpd_id, &["gobgp", "neighbor"]);
    assert!(!state.contains("Establ"), "the session is down: {state}");
}

/// The same peer with `withdraw`, the default: the Cease is sent and GoBGP
/// drops our route at once (RFC 4724 §4). Shows that the observation above
/// can see a flush, and that `withdraw` is unchanged.
#[tokio::test]
async fn withdraw_shutdown_makes_a_graceful_restart_peer_without_n_drop_our_routes() {
    let h = originated(120, "withdraw", false).await;

    stop_ironbgpd(&h);

    wait_for_gobgp_rib_withdrawn(&h.gobgpd_id, RETAINED, Duration::from_secs(10))
        .await
        .expect("GoBGP retained our route after a Cease");
}

/// RFC 8538 §4, unchanged by #340: with "N" exchanged `retain` sends the plain
/// Cease, which is "Graceful", and GoBGP keeps the route stale.
#[tokio::test]
async fn retain_shutdown_leaves_a_peer_that_exchanged_n_holding_our_routes_stale() {
    let h = originated(120, "retain", true).await;

    stop_ironbgpd(&h);

    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        gobgp_stale(&h.gobgpd_id, RETAINED),
        Ok(Some(true)),
        "GoBGP should hold our route as stale after a Graceful Cease"
    );
}
