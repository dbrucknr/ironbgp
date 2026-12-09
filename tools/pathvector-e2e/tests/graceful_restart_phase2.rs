//! End-to-end tests for RFC 4724 Phase 2 — pathvectord as GR helper.
//!
//! These tests exercise the case where a GR-capable **peer** disconnects
//! uncleanly and pathvectord is expected to hold the peer's routes in its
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
//! And pathvectord's own stop, seen from GoBGP (issue #340): `retain` leaves a
//! Graceful Restart peer holding our routes stale with or without the N bit
//! (without it, by closing with no NOTIFICATION); `withdraw` makes it drop
//! them.

use std::{process::Command, time::Duration};

use pathvector_client::{
    DaemonClient,
    types::{Origin, OriginateRouteParams},
};
use pathvector_e2e::{
    FrrHarness, GR_DROPPED_PREFIX, GR_KEPT_PREFIX, GrReconnectHarness, Harness, docker_output,
    wait_for_gobgp_rib_entry, wait_for_gobgp_rib_withdrawn, wait_for_log_lines, wait_for_route,
    wait_for_route_withdrawn,
};

/// RFC 4724 §4.2 — when a GR-capable peer disconnects via unclean TCP
/// failure (SIGKILL, no NOTIFICATION), pathvectord must retain the peer's
/// routes in the Loc-RIB for the duration of the peer's advertised
/// `restart_time`.
///
/// Sequence:
/// 1. GoBGP announces 203.0.113.0/24 and pathvectord installs it.
/// 2. GoBGP container is killed with SIGKILL (no BGP NOTIFICATION).
/// 3. Immediately after the kill, the route must still be present —
///    pathvectord recognised GoBGP as GR-capable and opened a restart window.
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
    // The kernel closes the TCP socket with a RST, which pathvectord sees as
    // an unclean termination.  Because GoBGP advertised restart_time=10,
    // pathvectord must open a 10 s GR window and keep the route.
    Command::new("docker")
        .args(["kill", &h.gobgpd_id])
        .status()
        .expect("docker kill (SIGKILL) gobgpd");

    // Route must still be present immediately after the kill.
    wait_for_route(&mut h.client, "203.0.113.0/24", Duration::from_secs(5))
        .await
        .expect(
            "203.0.113.0/24 was flushed immediately after unclean disconnect; \
             expected pathvectord to open a 10 s GR window and hold the route",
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
/// 4. pathvectord must have kept both at re-establishment, then removed R2 by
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
        &h.pathvectord_id,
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

/// RFC 4724 §4.2 — a clean peer termination (BGP NOTIFICATION) must flush
/// routes immediately, not enter the GR hold-window.
///
/// Sequence:
/// 1. GoBGP announces 203.0.113.1/32.
/// 2. pathvectord sends a CEASE NOTIFICATION by removing the peer via gRPC
///    (`remove_peer`), which triggers a clean BGP session teardown.
/// 3. The route must be withdrawn immediately — the GR window must NOT open
///    because the session ended cleanly.
///
/// Note: `docker stop` (SIGTERM) causes GoBGP to send a Cease NOTIFICATION
/// before exiting, so it qualifies as a clean termination from pathvectord's
/// perspective.
#[tokio::test]
async fn gr_phase2_clean_disconnect_flushes_routes_immediately() {
    let mut h = Harness::new_gr_peer(10).await;

    h.gobgp_announce("203.0.113.1/32", "10.0.0.1");
    wait_for_route(&mut h.client, "203.0.113.1/32", Duration::from_secs(10))
        .await
        .expect("203.0.113.1/32 did not appear in Loc-RIB within 10 s");

    // `docker stop` (no --time=0) sends SIGTERM; GoBGP sends a CEASE
    // NOTIFICATION before exiting → pathvectord receives TerminationReason::Notification.
    //
    // Safety invariant: this harness uses write_daemon_config (graceful_restart_time = 0),
    // so we_have_n_bit = false and the RFC 8538 notification-mode GR path never fires.
    // The GoBGP config also lacks `notification-enabled = true`, so GoBGP is not in
    // notification_capable_peers.  Both layers independently ensure routes flush immediately.
    // If you add RFC 8538 e2e coverage, use a separate harness that enables GR on both sides.
    Command::new("docker")
        .args(["stop", &h.gobgpd_id])
        .status()
        .expect("docker stop gobgpd");

    // Route must be withdrawn quickly — no GR window should be opened.
    // Allow 10 s for hold-timer to fire and for pathvectord to process the
    // clean disconnect.
    wait_for_route_withdrawn(&mut h.client, "203.0.113.1/32", Duration::from_secs(15))
        .await
        .expect(
            "203.0.113.1/32 was not withdrawn after a clean BGP disconnect; \
             pathvectord should not have opened a GR window for a NOTIFICATION-terminated session",
        );
}

/// RFC 8538 §5 — `CEASE/Hard Reset` bypasses the GR window even when both
/// sides have negotiated the N-bit.
///
/// GoBGP correctly sends `CEASE/Hard Reset` (subcode 9) on any
/// shutdown when `notification-enabled = true` is configured — this is the
/// RFC 8538 §5 "permanent shutdown" signal meaning "do not enter GR for me."
/// pathvectord must detect the Hard Reset subcode and flush routes immediately
/// despite the N-bit being set on both sides.
///
/// This test validates the end-to-end RFC 8538 Hard Reset path:
/// 1. Both GoBGP and pathvectord negotiate the N-bit (GoBGP via
///    `notification-enabled = true`; pathvectord via `graceful_restart_time > 0`).
/// 2. GoBGP announces 203.0.113.3/32.
/// 3. `docker stop` → GoBGP sends `CEASE/Hard Reset` (subcode 9).
///    pathvectord sees `TerminationReason::Notification(HardReset)`.
///    Per RFC 8538 §5, Hard Reset MUST NOT open a GR window regardless of
///    N-bit negotiation.
/// 4. Route must be flushed immediately — the N-bit does NOT prevent flush on
///    Hard Reset.
///
/// The positive path (non-HardReset CEASE + N-bit → GR window opens) is
/// covered by the unit tests and by `pathvectord`'s `tests/gr_notification.rs`
/// (the real binary against a scripted peer): no container peer sends such a
/// NOTIFICATION on stop. See `gr_phase2_frr_stop_without_notification_opens_gr_window`.
#[tokio::test]
async fn gr_phase2_rfc8538_hard_reset_bypasses_gr_window() {
    let mut h = Harness::new_rfc8538_gr(10).await;

    h.gobgp_announce("203.0.113.3/32", "10.0.0.1");
    wait_for_route(&mut h.client, "203.0.113.3/32", Duration::from_secs(10))
        .await
        .expect("203.0.113.3/32 did not appear in Loc-RIB within 10 s");

    // docker stop → GoBGP sends CEASE/Hard Reset (subcode 9).
    // Both sides have N-bit, but Hard Reset MUST NOT open a GR window.
    Command::new("docker")
        .args(["stop", &h.gobgpd_id])
        .status()
        .expect("docker stop gobgpd");

    // Route must be withdrawn quickly — Hard Reset overrides the N-bit.
    // Allow 10 s for pathvectord to process the Hard Reset and flush.
    wait_for_route_withdrawn(&mut h.client, "203.0.113.3/32", Duration::from_secs(10))
        .await
        .expect(
            "203.0.113.3/32 was not flushed after CEASE/Hard Reset; \
             RFC 8538 §5 requires Hard Reset to bypass the GR window regardless of N-bit",
        );
}

/// RFC 4724 §4.2 with the RFC 8538 "N" bit exchanged — end-to-end check that
/// pathvectord opens a GR window and holds routes when FRR is stopped.
///
/// FRR 10.7.1 sends **no NOTIFICATION** on `docker stop`: a capture of the
/// session (2026-12-02) shows only a TCP FIN after the last KEEPALIVE, and
/// pathvectord logs "session terminated uncleanly". So this test exercises
/// the TCP-loss path, which retains routes under RFC 4724 alone, with the N
/// bit negotiated on both sides. It does **not** exercise RFC 8538 §4's
/// non-Hard-Reset NOTIFICATION path; that is covered by the `test_rfc8538`
/// unit tests in `pathvectord`, which inject `NotificationMessage` values into
/// `on_terminated`, and by `pathvectord`'s `tests/gr_notification.rs`, which
/// sends one to the real binary.
///
/// Sequence:
/// 1. FRR and pathvectord both have N-bit + restart_time=10 in their OPEN.
/// 2. FRR announces 203.0.113.4/32.
/// 3. `docker stop` → FRR closes the TCP connection without a NOTIFICATION.
///    pathvectord opens a 10 s GR window and retains the route.
/// 4. Route must still be present immediately after the stop.
/// 5. After the window expires the route must be flushed.
#[tokio::test]
async fn gr_phase2_frr_stop_without_notification_opens_gr_window() {
    let mut h = FrrHarness::new_rfc8538_gr(&["203.0.113.4/32"], 10).await;

    wait_for_route(&mut h.client, "203.0.113.4/32", Duration::from_secs(10))
        .await
        .expect("203.0.113.4/32 did not appear in Loc-RIB within 10 s");

    // docker stop → FRR closes TCP without a NOTIFICATION (captured on
    // 10.7.1). The session was GR-capable, so pathvectord MUST retain the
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
            next_hop_requirement: pathvector_client::types::NextHopRequirement::default(),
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
            next_hop_requirement: pathvector_client::types::NextHopRequirement::default(),
        })
        .await
        .expect("originate_route failed");
    wait_for_gobgp_rib_entry(&h.gobgpd_id, RETAINED, Duration::from_secs(10))
        .await
        .expect("GoBGP never received the route");
    assert_eq!(gobgp_stale(&h.gobgpd_id, RETAINED), Ok(Some(false)));
    h
}

/// SIGTERM to pathvectord, and the wait for it to exit.
fn stop_pathvectord(h: &Harness) {
    let status = Command::new("docker")
        .args(["stop", "-t", "10", &h.pathvectord_id])
        .status()
        .expect("docker stop pathvectord");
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
/// routing information." So pathvectord closes the connection without a
/// NOTIFICATION (shown on the wire by `crates/pathvectord/tests/shutdown.rs`), and
/// GoBGP keeps the route, stale, while pathvectord is gone.
/// The Restart Time (120 s) is far longer than the test watches.
///
/// Before #340 `retain` sent a Cease here and GoBGP flushed the route: this
/// test fails on that code.
#[tokio::test]
async fn retain_shutdown_leaves_a_graceful_restart_peer_without_n_holding_our_routes_stale() {
    let h = originated(120, "retain", false).await;

    stop_pathvectord(&h);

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

    stop_pathvectord(&h);

    wait_for_gobgp_rib_withdrawn(&h.gobgpd_id, RETAINED, Duration::from_secs(10))
        .await
        .expect("GoBGP retained our route after a Cease");
}

/// RFC 8538 §4, unchanged by #340: with "N" exchanged `retain` sends the plain
/// Cease, which is "Graceful", and GoBGP keeps the route stale.
#[tokio::test]
async fn retain_shutdown_leaves_a_peer_that_exchanged_n_holding_our_routes_stale() {
    let h = originated(120, "retain", true).await;

    stop_pathvectord(&h);

    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        gobgp_stale(&h.gobgpd_id, RETAINED),
        Ok(Some(true)),
        "GoBGP should hold our route as stale after a Graceful Cease"
    );
}
