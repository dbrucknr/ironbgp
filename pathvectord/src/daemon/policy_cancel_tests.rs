//! A policy call that its caller abandons (a client deadline, a reset stream)
//! must not leave the sidecar and the running daemon saying different things,
//! nor let a later change be lost.

use std::{fs, path::Path, sync::Arc, time::Duration};

use super::*;
use crate::{
    owner_only_file::{Disk, OsDisk, OwnerOnlyFile},
    persistence::{
        Action::{self, Reject},
        held_disk::gate,
        restore,
    },
};

const PEER: &str = "10.0.0.2";

fn peer() -> IpAddr {
    PEER.parse().unwrap()
}

/// A daemon with one peer that accepts both ways, saving to `path` over `disk`.
fn daemon(path: &Path, disk: Arc<dyn Disk>) -> Arc<RwLock<DaemonState>> {
    let mut cfg: config::Config = toml::from_str(&format!(
        "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\
         [[peers]]\naddress = \"{PEER}\"\nremote_as = 65002\n\
         import_default = \"accept\"\nexport_default = \"accept\"\n"
    ))
    .unwrap();
    let store = DynamicPeerStore::on(OwnerOnlyFile::on(path.to_path_buf(), disk));
    restore(&mut cfg, store.load().unwrap());
    let senders = cfg
        .peers
        .iter()
        .map(|p| (p.address, mpsc::channel(64).0))
        .collect();
    let mut state = DaemonState::new(
        65001,
        cfg.daemon.bgp_id,
        None,
        None,
        None,
        &cfg.peers,
        senders,
        vec![],
    );
    state.sidecar = Some(store);
    state.policy_ledger = cfg.restored.policies.clone();
    Arc::new(RwLock::new(state))
}

/// What the sidecar says was stored, and what the running daemon holds.
async fn on_disk_and_running(
    state: &RwLock<DaemonState>,
    path: &Path,
) -> (Vec<(Direction, Action)>, Vec<(Direction, Action)>) {
    let on_disk = DynamicPeerStore::new(path.to_path_buf())
        .load()
        .unwrap()
        .policies
        .iter()
        .map(|p| (p.direction, p.action))
        .collect();
    let running = state
        .read()
        .await
        .stored_policies()
        .iter()
        .map(|v| (v.stored.direction, v.stored.action))
        .collect();
    (on_disk, running)
}

/// Waits for anything still working on a change to finish with it.
async fn settle(state: &RwLock<DaemonState>) {
    let store = state.read().await.sidecar.clone().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(store.writer().await);
}

fn call(
    state: &Arc<RwLock<DaemonState>>,
    direction: Direction,
    action: Action,
) -> impl Future<Output = Result<crate::persistence::Persistence, PolicyChangeError>> + use<> {
    let state = Arc::clone(state);
    async move { change_policy(&state, peer(), direction, PolicyChange::Set(action)).await }
}

/// Abandoned while the sidecar is being written.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_abandoned_during_the_write_still_applies_what_it_saves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let (disk, held) = gate();
    let state = daemon(&path, disk);

    let mut first = Box::pin(call(&state, Direction::Export, Reject));
    tokio::select! {
        _ = &mut first => panic!("the write is held"),
        () = held.reached() => {}
    }
    drop(first);
    held.release();
    settle(&state).await;

    let (on_disk, running) = on_disk_and_running(&state, &path).await;
    assert_eq!(on_disk, running, "sidecar and running policy differ");
}

/// A change acknowledged after an abandoned one is not lost to it.
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_write_cannot_undo_a_later_acknowledged_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let (disk, held) = gate();
    let state = daemon(&path, disk);

    let mut first = Box::pin(call(&state, Direction::Export, Reject));
    tokio::select! {
        _ = &mut first => panic!("the write is held"),
        () = held.reached() => {}
    }
    drop(first);
    let second = tokio::spawn(call(&state, Direction::Import, Reject));
    // Long enough for the second call to finish, if nothing makes it wait.
    tokio::time::sleep(Duration::from_millis(300)).await;
    held.release();
    second
        .await
        .unwrap()
        .expect("the second change is acknowledged");
    settle(&state).await;

    let (on_disk, running) = on_disk_and_running(&state, &path).await;
    assert!(
        on_disk.contains(&(Direction::Import, Reject)),
        "the acknowledged change is gone from the sidecar: {on_disk:?}"
    );
    assert_eq!(on_disk, running, "sidecar and running policy differ");
}

/// Abandoned after the write, while waiting for the daemon state.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_abandoned_while_waiting_for_the_state_still_applies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let (disk, held) = gate();
    let state = daemon(&path, disk);

    let mut first = Box::pin(call(&state, Direction::Export, Reject));
    tokio::select! {
        _ = &mut first => panic!("the write is held"),
        () = held.reached() => {}
    }
    // The call holds no lock on the state now. Take it, as a busy daemon would.
    let busy = state.write().await;
    held.release();
    while !fs::read_to_string(&path).is_ok_and(|s| s.contains("reject")) {
        let waiting = tokio::time::timeout(Duration::from_millis(10), &mut first).await;
        assert!(waiting.is_err(), "the state is held");
    }
    // The write is done; let the call get as far as it can.
    let waiting = tokio::time::timeout(Duration::from_millis(100), &mut first).await;
    assert!(waiting.is_err(), "the state is held");
    drop(first);
    drop(busy);
    settle(&state).await;

    let (on_disk, running) = on_disk_and_running(&state, &path).await;
    assert_eq!(on_disk, running, "sidecar and running policy differ");
}

/// A clear is made the same way as a set.
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_clear_is_still_made_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    call(&daemon(&path, Arc::new(OsDisk)), Direction::Export, Reject)
        .await
        .unwrap();
    let (disk, held) = gate();
    let state = daemon(&path, disk);

    let mut clear = Box::pin(change_policy(
        &state,
        peer(),
        Direction::Export,
        PolicyChange::Clear,
    ));
    tokio::select! {
        _ = &mut clear => panic!("the write is held"),
        () = held.reached() => {}
    }
    drop(clear);
    held.release();
    settle(&state).await;

    let (on_disk, running) = on_disk_and_running(&state, &path).await;
    assert_eq!((on_disk, running), (vec![], vec![]));
}

/// Abandoned while another change holds the sidecar, so before its own write:
/// it is not made later.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_abandoned_before_its_write_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let state = daemon(&path, Arc::new(OsDisk));
    let store = state.read().await.sidecar.clone().unwrap();
    let other = store.writer().await;

    let waiting = tokio::time::timeout(
        Duration::from_millis(50),
        call(&state, Direction::Export, Reject),
    )
    .await;
    assert!(waiting.is_err());
    drop(other);
    settle(&state).await;

    let (on_disk, running) = on_disk_and_running(&state, &path).await;
    assert_eq!((on_disk, running), (vec![], vec![]));
}

/// The same with a reader holding the state and the request's task aborted:
/// what runs must be what a restart on the same sidecar would give.
#[tokio::test(flavor = "multi_thread")]
async fn an_aborted_request_leaves_what_a_restart_would_give() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dynamic_peers.toml");
    let state = daemon(&path, Arc::new(OsDisk));

    let reader = state.read().await;
    let request = tokio::spawn(call(&state, Direction::Export, Reject));
    while !fs::read_to_string(&path).is_ok_and(|s| s.contains("reject")) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // Long enough for the request to be waiting for the state.
    tokio::time::sleep(Duration::from_millis(100)).await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    drop(reader);
    settle(&state).await;

    let restarted = daemon(&path, Arc::new(OsDisk));
    let (_, running) = on_disk_and_running(&state, &path).await;
    let (_, after_restart) = on_disk_and_running(&restarted, &path).await;
    assert_eq!(running, after_restart);
    assert_eq!(running, vec![(Direction::Export, Reject)]);
}
