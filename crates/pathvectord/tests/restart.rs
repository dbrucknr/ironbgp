//! What survives a restart of the real `pathvectord` binary: one test per row,
//! or group of rows, of the matrix in `crates/pathvectord/PERSISTENCE.md`.
//!
//! Each test starts the daemon, changes it over the management API, kills it
//! (SIGKILL, as in a crash), starts it again on the same files and looks at
//! what it does. Where a change affects what a peer is sent, the evidence is
//! the messages a peer on loopback receives, not what an RPC reports.

mod common;

use std::{
    collections::BTreeSet,
    net::IpAddr,
    time::{Duration, Instant},
};

use common::*;
use pathvector_client::{
    DaemonClient as _,
    types::{AddPeerParams, PolicyDirection},
};
use pathvector_session::message::BgpMessage;

// ── The matrix ───────────────────────────────────────────────────────────────

/// `AddPeer` and `RemovePeer`: saved for dynamic peers; the config file
/// decides about the peers it names. A dynamic peer's stored policy goes with
/// it.
#[tokio::test]
async fn dynamic_peer_changes_survive_a_restart() {
    let site = Site::new(static_peer("192.0.2.10", 65010) + &static_peer("192.0.2.11", 65011));
    let mut daemon = site.start().await;

    daemon
        .client
        .add_peer(AddPeerParams {
            export_default: Some(false),
            ..dynamic_peer("192.0.2.20", 65020)
        })
        .await
        .unwrap();
    daemon.wait_for_peer(ip("192.0.2.20"), true).await;
    // A later policy change is saved beside the peer, not written into it.
    daemon
        .client
        .set_export_default("192.0.2.20", true)
        .await
        .unwrap();
    daemon
        .client
        .add_peer(dynamic_peer("192.0.2.21", 65021))
        .await
        .unwrap();
    daemon.wait_for_peer(ip("192.0.2.21"), true).await;
    daemon.client.remove_peer(ip("192.0.2.21")).await.unwrap();
    daemon.wait_for_peer(ip("192.0.2.21"), false).await;

    // A static peer removed at runtime, and another removed and added back
    // with other settings.
    daemon.client.remove_peer(ip("192.0.2.10")).await.unwrap();
    daemon.client.remove_peer(ip("192.0.2.11")).await.unwrap();
    daemon.wait_for_peer(ip("192.0.2.10"), false).await;
    daemon.wait_for_peer(ip("192.0.2.11"), false).await;
    daemon
        .client
        .add_peer(dynamic_peer("192.0.2.11", 64999))
        .await
        .unwrap();
    site.wait_for_sidecar(|t| t.contains("192.0.2.11") && !t.contains("192.0.2.21"))
        .await;
    assert!(site.sidecar_text().starts_with("version = 1\n"));
    assert!(site.sidecar_text().contains("export_default = \"reject\""));
    daemon.kill();

    let mut daemon = site.start().await;
    assert_eq!(
        daemon.peers().await,
        BTreeSet::from([
            (ip("192.0.2.10"), 65010),
            (ip("192.0.2.11"), 65011),
            (ip("192.0.2.20"), 65020),
        ])
    );
    let stored = daemon.client.list_stored_policies().await.unwrap();
    assert_eq!(
        stored
            .iter()
            .map(|p| (p.peer, p.accept))
            .collect::<Vec<_>>(),
        [(ip("192.0.2.20"), true)]
    );
    daemon.client.remove_peer(ip("192.0.2.20")).await.unwrap();
    site.wait_for_sidecar(|t| !t.contains("192.0.2.20")).await;
    assert!(
        daemon
            .client
            .list_stored_policies()
            .await
            .unwrap()
            .is_empty()
    );
}

/// `OriginateRoute(s)` and `WithdrawOriginatedRoute(s)`: nothing originated
/// survives, the instance ID says so, and the controller sends its set again.
///
/// It also records what a Graceful Restart peer sees. RFC 4724 §4.2: if the F
/// bit for a family is not set in the capability received on re-establishment,
/// "the Receiving Speaker MUST immediately remove all the stale routes from
/// the peer that it is retaining for that address family". §4: End-of-RIB
/// follows the initial update "including the case when there is no update to
/// send". So the peer drops what it retained as the session comes back, before
/// anything can be replayed.
#[tokio::test]
async fn originated_routes_are_lost_and_the_instance_id_changes() {
    let peer = RoutePeer::bind().await;
    let site = peer.site("export_default = \"accept\"");
    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    assert!(session.initial_update().await.is_empty());

    let (first_instance, none) = daemon.originated().await;
    assert!(none.is_empty());
    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();
    daemon
        .client
        .originate_routes(vec![route("203.0.113.0/24"), route("203.0.113.128/25")])
        .await
        .unwrap();
    daemon
        .client
        .originate_route(route("2001:db8:100::/48"))
        .await
        .unwrap();
    session
        .expect_announced(&[
            "198.51.100.0/24",
            "203.0.113.0/24",
            "203.0.113.128/25",
            "2001:db8:100::/48",
        ])
        .await;
    daemon
        .client
        .withdraw_originated_route("203.0.113.128/25")
        .await
        .unwrap();
    daemon
        .client
        .withdraw_originated_routes(vec!["203.0.113.0/24".to_owned()])
        .await
        .unwrap();
    assert_eq!(
        daemon.originated().await,
        (
            first_instance.clone(),
            vec!["198.51.100.0/24".to_owned(), "2001:db8:100::/48".to_owned()]
        )
    );
    daemon.kill();

    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    assert_eq!(session.forwarding_state_bits(), [false, false]);
    assert_eq!(session.initial_update().await, Announced::new());
    assert!(session.announced_while_quiet().await.is_empty());
    let (second_instance, none) = daemon.originated().await;
    assert!(none.is_empty());
    assert_ne!(second_instance, first_instance);

    // The replay: the whole desired set again.
    daemon
        .client
        .originate_routes(vec![route("198.51.100.0/24"), route("2001:db8:100::/48")])
        .await
        .unwrap();
    session
        .expect_announced(&["198.51.100.0/24", "2001:db8:100::/48"])
        .await;
    assert_eq!(daemon.originated().await.0, second_instance);
}

/// Waits until the daemon has accepted a route from the peer at `peer`, or
/// asserts that it only received it.
async fn expect_import(daemon: &mut Daemon, peer: IpAddr, accepted: bool) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let state = daemon.client.get_peer(peer).await.unwrap();
        // `received` is counted before policy, `accepted` after.
        if state.prefixes_received == 1 && state.prefixes_accepted == u32::from(accepted) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "received {} accepted {}",
            state.prefixes_received,
            state.prefixes_accepted
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// `SetImportDefault` and `SetExportDefault` are saved: an acknowledged
/// restriction on a peer the config file leaves open is still in force after a
/// crash, in both directions. `SoftReset` has nothing to keep.
#[tokio::test]
async fn an_acknowledged_restriction_survives_a_restart() {
    let peer = RoutePeer::bind().await;
    let site = peer.site("import_default = \"accept\"\nexport_default = \"accept\"");

    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    session.initial_update().await;
    daemon
        .client
        .set_import_default("127.0.0.2", false)
        .await
        .unwrap();
    daemon
        .client
        .set_export_default("127.0.0.2", false)
        .await
        .unwrap();
    daemon.client.soft_reset(ROUTE_PEER, "ipv4").await.unwrap();
    // Saved by the time the calls returned: no waiting before the kill.
    daemon.kill();

    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    assert!(session.initial_update().await.is_empty());
    session.announce("192.0.2.128/25").await;
    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();
    assert!(session.announced_while_quiet().await.is_empty());
    expect_import(&mut daemon, ROUTE_PEER, false).await;

    // Clearing the export restriction returns to the config file, durably.
    daemon
        .client
        .clear_stored_policy(ROUTE_PEER, PolicyDirection::Export)
        .await
        .unwrap();
    session.expect_announced(&["198.51.100.0/24"]).await;
    daemon.kill();

    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    session.initial_update().await;
    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();
    session.expect_announced(&["198.51.100.0/24"]).await;
    let stored: Vec<_> = daemon
        .client
        .list_stored_policies()
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.direction, p.accept))
        .collect();
    assert_eq!(stored, [(PolicyDirection::Import, false)]);
}

/// A change that cannot be saved fails, and the running policy and the next
/// start are as before.
#[tokio::test]
async fn a_restriction_that_cannot_be_saved_fails_the_call() {
    let peer = RoutePeer::bind().await;
    let site = peer.site("export_default = \"accept\"");
    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    session.initial_update().await;
    // A directory where the sidecar's temporary file goes.
    std::fs::create_dir(site.sidecar().with_extension("tmp")).unwrap();

    let refused = daemon.client.set_export_default("127.0.0.2", false).await;

    let error = refused.unwrap_err().to_string();
    assert!(error.contains("not saved"), "{error}");
    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();
    session.expect_announced(&["198.51.100.0/24"]).await;
    assert!(
        daemon
            .client
            .list_stored_policies()
            .await
            .unwrap()
            .is_empty()
    );
}

/// The config file changes while the daemon is down: a stored permission does
/// not outlast a new restriction in the file, and the daemon says so.
#[tokio::test]
async fn a_config_file_restriction_added_later_wins_over_a_stored_permission() {
    let peer = RoutePeer::bind().await;
    let mut site = peer.site("export_default = \"accept\"");
    let mut daemon = site.start().await;
    peer.accept(&daemon).await.initial_update().await;
    daemon
        .client
        .set_export_default("127.0.0.2", true)
        .await
        .unwrap();
    daemon.kill();

    site.peers = peer.table("export_default = \"reject\"");
    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    session.initial_update().await;
    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();

    assert!(session.announced_while_quiet().await.is_empty());
    let stored = daemon.client.list_stored_policies().await.unwrap();
    assert_eq!(stored[0].in_force_ipv4, Some(false));
    assert!(stored[0].definition_changed);
    assert!(
        daemon.log_text().contains("reject wins"),
        "{}",
        daemon.log_text()
    );
}

/// A maximum-prefix latch is not saved: a restart lets the session back.
#[tokio::test]
async fn a_max_prefix_latch_is_cleared_by_a_restart() {
    let peer = FakePeer::bind().await;
    let site = Site::new(
        peer.table("import_default = \"accept\"\nmax_prefixes_v4 = 1\nconnect_retry_time = 1"),
    );

    let daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;
    session.announce("192.0.2.0/25").await;
    session.announce("192.0.2.128/25").await;
    loop {
        match session.recv().await {
            BgpMessage::Notification(_) => break,
            BgpMessage::Keepalive | BgpMessage::Update(_) => {}
            other => panic!("expected a NOTIFICATION, got {other:?}"),
        }
    }
    // Three connect-retry times with no dial.
    assert!(
        !peer.is_dialled_within(Duration::from_secs(3)).await,
        "a latched session must not reconnect"
    );
    daemon.kill();

    let _daemon = site.start().await;
    peer.accept().await.initial_update().await;
}

// ── The sidecar at startup ───────────────────────────────────────────────────

#[tokio::test]
async fn an_unversioned_sidecar_is_loaded_and_migrated_by_the_next_change() {
    let site = Site::new("");
    std::fs::write(
        site.sidecar(),
        "[[peers]]\naddress = \"192.0.2.20\"\nport = 179\nremote_as = 65020\n\
         is_rr_client = false\nnext_hop_self = false\n",
    )
    .unwrap();

    let mut daemon = site.start().await;
    assert_eq!(
        daemon.peers().await,
        BTreeSet::from([(ip("192.0.2.20"), 65020)])
    );
    daemon
        .client
        .add_peer(dynamic_peer("192.0.2.21", 65021))
        .await
        .unwrap();
    site.wait_for_sidecar(|t| t.starts_with("version = 1\n") && t.contains("192.0.2.21"))
        .await;
    daemon.kill();

    let mut daemon = site.start().await;
    assert_eq!(daemon.peers().await.len(), 2);
}

#[test]
fn a_damaged_or_newer_sidecar_stops_the_start() {
    let cases = [
        ("", "no `peers` list"),
        ("[[peers]]\naddress = \"192.0.2.", "not valid TOML"),
        ("version = 2\npeers = []\n", "newer than this pathvectord"),
        (
            "version = 1\n[[peers]]\naddress = \"192.0.2.20\"\nremote_as = 0\n",
            "AS 0",
        ),
    ];
    for (text, why) in cases {
        let site = Site::new("");
        std::fs::write(site.sidecar(), text).unwrap();

        let out = site.run_to_exit();

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{text:?}");
        assert!(stderr.contains(why), "{text:?}: {stderr}");
        assert!(stderr.contains("dynamic_peers.toml"), "{stderr}");
        assert_eq!(site.sidecar_text(), text, "the file must be left alone");
    }
}

/// Export, lose the sidecar to damage, restore, start.
#[tokio::test]
async fn an_exported_backup_restores_the_dynamic_peers() {
    let site = Site::new("");
    let backup = site.dir.path().join("backup.toml");
    let mut daemon = site.start().await;
    daemon
        .client
        .add_peer(dynamic_peer("192.0.2.20", 65020))
        .await
        .unwrap();
    site.wait_for_sidecar(|t| t.contains("192.0.2.20")).await;

    // Exporting needs no stop.
    let out = site.sidecar_command("export", Some(&backup));
    assert!(out.status.success(), "{out:?}");
    daemon.kill();

    std::fs::write(site.sidecar(), "garbage").unwrap();
    assert!(!site.sidecar_command("check", None).status.success());
    assert!(!site.run_to_exit().status.success());

    let out = site.sidecar_command("restore", Some(&backup));
    assert!(out.status.success(), "{out:?}");
    assert!(site.sidecar_command("check", None).status.success());

    let mut daemon = site.start().await;
    assert_eq!(
        daemon.peers().await,
        BTreeSet::from([(ip("192.0.2.20"), 65020)])
    );
}
