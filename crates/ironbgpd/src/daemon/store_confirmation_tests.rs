// daemon/store_confirmation_tests.rs — when an originated-route store this
// start did not believe becomes one a later start may believe (#501,
// ADR-073).
//
// Expected behaviour from RFC 4724, not from the implementation. §4.2: once
// the session is re-established, if the Forwarding State bit "is not set in
// the newly received Graceful Restart Capability ... the Receiving Speaker
// MUST immediately remove all the stale routes from the peer that it is
// retaining". So a peer that has had a session with this process, begun
// with F = 0, holds no route from before it. Until every peer has, one may
// still retain routes the new store does not hold, and §3's "preserved
// during the previous BGP restart" would not be true of them.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use ironbgp_types::PeerType;

use super::DaemonState;
use crate::config;
use crate::originated_store::{Opened, OriginatedStore};

const LOCAL_AS: u32 = 65001;

fn peer(i: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(10, 0, 1, i + 1))
}

/// A daemon with `peers` configured peers and a store it began unconfirmed,
/// as a first start does.
fn daemon(peers: u8, dir: &tempfile::TempDir) -> (DaemonState, OriginatedStore) {
    let mut toml = format!("[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"10.0.0.1\"\n");
    for i in 0..peers {
        write!(
            toml,
            "[[peers]]\naddress = \"{}\"\nremote_as = 65002\n",
            peer(i)
        )
        .unwrap();
    }
    let cfg: config::Config = toml::from_str(&toml).unwrap();
    let mut state = DaemonState::new(
        LOCAL_AS,
        Ipv4Addr::new(10, 0, 0, 1),
        None,
        None,
        None,
        &cfg.peers,
        HashMap::new(),
        vec![],
    );
    let (store, opened) = OriginatedStore::open(&dir.path().join("store"), Arc::new(|_| {}));
    assert!(matches!(opened, Opened::Missing), "{opened:?}");
    let store = store.unwrap();
    state.originated_store = Some(store.clone());
    state.store_awaits_confirmation = true;
    (state, store)
}

fn establish(state: &mut DaemonState, i: u8) {
    state.on_established(
        peer(i),
        Ipv4Addr::new(10, 0, 2, i + 1),
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );
}

/// Waits until the store says it is confirmed (the confirmation is written
/// in the background), failing after a generous deadline.
async fn confirmed(store: &OriginatedStore) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while store.is_confirmed().await != Some(true) {
        assert!(tokio::time::Instant::now() < deadline, "never confirmed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// One peer told F = 0 of two is not enough: the other may still retain
/// routes from before this process. The second confirms it.
#[tokio::test]
async fn the_store_is_confirmed_once_every_configured_peer_has_had_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, store) = daemon(2, &dir);
    establish(&mut state, 0);
    assert!(state.store_awaits_confirmation, "one peer of two");
    // Nothing was asked for: nothing can confirm it behind the check's back.
    tokio::task::yield_now().await;
    assert_eq!(store.is_confirmed().await, Some(false));

    establish(&mut state, 1);
    assert!(!state.store_awaits_confirmation);
    confirmed(&store).await;
}

/// A store this start believed, or one whose first OPENs claimed F = 1 on
/// another account (ADR-027): `store_awaits_confirmation` is clear, and
/// sessions confirm nothing. With F = 1 the peer kept the routes it retained,
/// which a store this start began does not hold.
#[tokio::test]
async fn sessions_confirm_nothing_unless_the_start_awaits_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, store) = daemon(1, &dir);
    state.store_awaits_confirmation = false;
    establish(&mut state, 0);
    tokio::task::yield_now().await;
    assert_eq!(store.is_confirmed().await, Some(false));
}

/// A peer being removed is not waited for: it will have no session to be
/// told in.
#[tokio::test]
async fn a_peer_being_removed_is_not_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, store) = daemon(2, &dir);
    state.pending_removal.insert(peer(1));
    establish(&mut state, 0);
    assert!(!state.store_awaits_confirmation);
    confirmed(&store).await;
}

/// Codex review of #504: peer 0 established, then peer 1, which never had a
/// session, is removed. The remaining peers have all been told F = 0, so the
/// removal itself confirms the store; nothing else would until peer 0
/// reconnected. Here the removal at `Retired` (`remove_peer`); the
/// `RemovePeer` command is in `replay_tests`.
#[tokio::test]
async fn removing_the_last_peer_not_told_confirms_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, store) = daemon(2, &dir);
    establish(&mut state, 0);
    assert!(state.store_awaits_confirmation, "peer 1 not yet told");
    assert!(state.remove_peer(peer(1)));
    assert!(!state.store_awaits_confirmation);
    confirmed(&store).await;
}
