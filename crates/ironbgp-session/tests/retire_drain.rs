//! The drain that finishes a retired session's close: owned, bounded,
//! observable, and gone when it is done (ADR-058, #344).
//!
//! Retiring writes the NOTIFICATION, ends the sending direction and reports
//! `Retired`. RFC 9293 §3.6.1: "a host is permitted to continue sending data
//! in the open direction on a half-closed connection", and closing with data
//! "received after CLOSE is called" SHOULD reset it, losing what was not yet
//! sent. So the connection is read until the peer ends its side, or until the
//! close deadline: `CLOSE_FLUSH_TIMEOUT` (5 s) from the close, the write
//! included.
//!
//! Every test runs with paused tokio time over a mock transport whose closing
//! connection is read until the peer closes it, as a socket's is.

mod supervision_support;

use std::time::Duration;

use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use tokio::time::Instant;

use ironbgp_session::message::{BgpMessage, CeaseError, NotificationError, NotificationMessage};
use ironbgp_session::transport::{
    CloseDrains, NotificationDelivery, SessionCommand, SessionEvent, SessionHandle,
    SpawnedSessionHandle,
};
use supervision_support::*;

/// The session's close deadline (`CLOSE_FLUSH_TIMEOUT`, crate-private).
const CLOSE_DEADLINE: Duration = Duration::from_secs(5);

const EXPIRED: &str = "ironbgp_session_close_drain_expired_total";

fn deconfigured() -> NotificationMessage {
    NotificationMessage {
        error: NotificationError::Cease(CeaseError::PeerDeconfigured),
        data: vec![],
    }
}

/// An Established session whose drains go to `drains`.
async fn session(drains: &CloseDrains) -> (SpawnedSessionHandle, MockPeer) {
    let mut config = config(90);
    config.close_drains = drains.clone();
    let (handle, peer, _) = established_on(config, mock_draining()).await;
    (handle, peer)
}

/// Remove the session as `RemovePeer` does, and return what `Retired` said
/// and when it came.
async fn retire(handle: &mut SpawnedSessionHandle) -> (NotificationDelivery, Instant) {
    let commands = handle.stop_sender();
    commands
        .send(SessionCommand::HardStop(deconfigured()))
        .await
        .unwrap();
    commands.send(SessionCommand::Retire).await.unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(60), handle.next_event())
            .await
            .expect("no Retired")
        {
            Some(SessionEvent::Retired(delivery)) => return (delivery, Instant::now()),
            Some(_) => {}
            None => panic!("the session ended without Retired"),
        }
    }
}

fn expired_count(snapshotter: &Snapshotter) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == EXPIRED)
        .map(|(.., value)| match value {
            DebugValue::Counter(n) => n,
            other => panic!("{EXPIRED} is not a counter: {other:?}"),
        })
        .sum()
}

/// The peer ends its side: the drain ends with it, well before the deadline,
/// and lets go of the connection. Control: until then the drain is counted
/// and holds the connection, which is what makes a leftover drain visible.
#[tokio::test(start_paused = true)]
async fn a_drain_ends_when_the_peer_ends_the_connection() {
    let drains = CloseDrains::new();
    let (mut handle, mut peer) = session(&drains).await;
    let (delivery, _) = retire(&mut handle).await;

    assert_eq!(delivery, NotificationDelivery::Written);
    assert!(
        peer.shut_down(),
        "Retired came before the sending side ended"
    );
    assert!(
        peer.sent()
            .iter()
            .any(|s| matches!(&s.msg, BgpMessage::Notification(n) if *n == deconfigured())),
        "the Cease was not written"
    );
    // Logical retirement: the session ended, its connection did not.
    assert!(handle.next_event().await.is_none(), "events after Retired");
    tokio::time::sleep(CLOSE_DEADLINE / 2).await;
    settle().await;
    assert_eq!(drains.in_progress(), 1, "control: the drain is counted");
    assert!(
        peer.connection_open(),
        "control: the drain holds the connection"
    );

    peer.close();
    settle().await;
    assert_eq!(
        drains.in_progress(),
        0,
        "the drain outlived the peer's close"
    );
    assert!(!peer.connection_open(), "the drain kept the connection");
    // Done without waiting out the deadline.
    tokio::time::timeout(Duration::ZERO, drains.wait())
        .await
        .expect("wait() did not resolve with no drain left");
}

/// A peer that never ends its side: the drain gives up at the close deadline,
/// says so in the log and in `ironbgp_session_close_drain_expired_total`,
/// and drops the connection. Control: a moment before the deadline it is
/// still draining and nothing has been counted.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_drain_the_peer_never_ends_expires_at_the_close_deadline_and_is_counted() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);

    let drains = CloseDrains::new();
    let (mut handle, peer) = session(&drains).await;
    let closed_at = Instant::now();
    let (delivery, _) = retire(&mut handle).await;
    assert_eq!(delivery, NotificationDelivery::Written);

    tokio::time::sleep_until(closed_at + CLOSE_DEADLINE - Duration::from_millis(1)).await;
    settle().await;
    assert_eq!(drains.in_progress(), 1, "control: still draining");
    assert!(peer.connection_open(), "control: the connection is held");
    assert_eq!(
        expired_count(&snapshotter),
        0,
        "control: nothing counted yet"
    );

    drains.wait().await;
    let ended = Instant::now();
    assert!(
        ended <= closed_at + CLOSE_DEADLINE,
        "the drain outlived the close deadline: {:?}",
        ended - closed_at
    );
    assert!(
        !peer.connection_open(),
        "the expired drain kept the connection"
    );
    assert_eq!(expired_count(&snapshotter), 1);
}

/// The expiry belongs to the session that retired. Its owner may have removed
/// the peer at `Retired` and added it again, with counters of its own, before
/// the drain expires (issue #243): those stay untouched. Another recorder
/// stands for them here.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn an_expiry_after_the_peer_was_added_again_is_not_the_new_peers() {
    let removed = DebuggingRecorder::new();
    let guard = metrics::set_default_local_recorder(&removed);
    let drains = CloseDrains::new();
    let (mut handle, _peer) = session(&drains).await;
    retire(&mut handle).await;
    assert_eq!(drains.in_progress(), 1, "precondition");
    drop(guard);

    let added_again = DebuggingRecorder::new();
    let _guard = metrics::set_default_local_recorder(&added_again);
    drains.wait().await;
    assert_eq!(drains.expired(), 1, "precondition: it did expire");
    assert_eq!(expired_count(&added_again.snapshotter()), 0);
    assert_eq!(expired_count(&removed.snapshotter()), 1);
}

/// The deadline counts from the close, writing included: a NOTIFICATION that
/// took 3 s to write leaves the drain 2 s, not another 5.
#[tokio::test(start_paused = true)]
async fn the_close_deadline_covers_the_write_and_the_drain_together() {
    let drains = CloseDrains::new();
    let (mut handle, peer) = session(&drains).await;
    peer.set_reading(false);
    let closed_at = Instant::now();
    let commands = handle.stop_sender();
    commands
        .send(SessionCommand::HardStop(deconfigured()))
        .await
        .unwrap();
    commands.send(SessionCommand::Retire).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    peer.set_reading(true);
    let delivery = loop {
        if let Some(SessionEvent::Retired(delivery)) = handle.next_event().await {
            break delivery;
        }
    };
    assert_eq!(delivery, NotificationDelivery::Written);
    assert_eq!(drains.in_progress(), 1, "control: the drain started");

    drains.wait().await;
    assert_eq!(Instant::now() - closed_at, CLOSE_DEADLINE);
}

/// Zero window: the peer takes nothing, so the NOTIFICATION is never written.
/// `Retired` reports that at the close deadline, the unwritten data is
/// discarded, and no drain is left: there is nothing to deliver.
#[tokio::test(start_paused = true)]
async fn a_zero_window_retires_not_written_at_the_deadline_without_a_drain() {
    let drains = CloseDrains::new();
    let (mut handle, peer) = session(&drains).await;
    peer.set_reading(false);
    let closed_at = Instant::now();
    let (delivery, retired_at) = retire(&mut handle).await;

    assert_eq!(delivery, NotificationDelivery::NotWritten);
    assert_eq!(retired_at - closed_at, CLOSE_DEADLINE);
    assert!(
        peer.aborted(),
        "the unwritten NOTIFICATION was not discarded"
    );
    assert!(!peer.shut_down(), "a FIN was sent after data that was not");
    assert_eq!(
        drains.in_progress(),
        0,
        "a drain for a connection that wrote nothing"
    );
    assert!(!peer.connection_open());
}

/// A write that fails: `Retired` reports `NotWritten` at once, and no drain is
/// started for the broken connection.
#[tokio::test(start_paused = true)]
async fn a_failed_write_retires_not_written_without_a_drain() {
    let drains = CloseDrains::new();
    let (mut handle, peer) = session(&drains).await;
    peer.break_writes();
    let closed_at = Instant::now();
    let (delivery, retired_at) = retire(&mut handle).await;

    assert_eq!(delivery, NotificationDelivery::NotWritten);
    assert_eq!(retired_at, closed_at, "a failed write waited");
    assert_eq!(drains.in_progress(), 0);
    assert!(!peer.connection_open());
}

/// Several sessions retired together drain concurrently: one deadline, not
/// one after another. Control: each drain is counted until it ends.
#[tokio::test(start_paused = true)]
async fn retired_sessions_drain_concurrently() {
    let drains = CloseDrains::new();
    let mut sessions = Vec::new();
    for _ in 0..4 {
        sessions.push(session(&drains).await);
    }
    let closed_at = Instant::now();
    for (handle, _) in &mut sessions {
        let commands = handle.stop_sender();
        commands
            .send(SessionCommand::HardStop(deconfigured()))
            .await
            .unwrap();
        commands.send(SessionCommand::Retire).await.unwrap();
    }
    for (handle, _) in &mut sessions {
        while handle.next_event().await.is_some() {}
    }
    settle().await;
    assert_eq!(drains.in_progress(), 4, "control: every drain is counted");

    drains.wait().await;
    assert_eq!(Instant::now() - closed_at, CLOSE_DEADLINE);
}

/// Cancellation: the runtime shuts down with a drain still running. The drain
/// is dropped with it, closes its connection, and is no longer counted.
/// Control: before the shutdown it was running.
#[test]
fn a_drain_cancelled_by_its_runtime_closes_the_connection_and_is_not_counted() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let drains = CloseDrains::new();
    let peer = runtime.block_on(async {
        let (mut handle, peer) = session(&drains).await;
        let (delivery, _) = retire(&mut handle).await;
        assert_eq!(delivery, NotificationDelivery::Written);
        settle().await;
        peer
    });
    assert_eq!(drains.in_progress(), 1, "control: the drain is running");
    assert!(
        peer.connection_open(),
        "control: the drain holds the connection"
    );

    drop(runtime);

    assert_eq!(
        drains.in_progress(),
        0,
        "a cancelled drain is still counted"
    );
    assert!(
        !peer.connection_open(),
        "a cancelled drain kept the connection"
    );
}
