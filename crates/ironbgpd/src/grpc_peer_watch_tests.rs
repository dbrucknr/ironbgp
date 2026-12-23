// grpc_peer_watch_tests.rs — a `WatchPeers` subscriber is sent each peer's
// changes, however many signals wake it (#625).
//
// The oracle is what the test did to the peers. Events are counted, and what
// ends a count is an event the test causes last (a removal), not a wait.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironbgp_rib::RouteBuilder;
use ironbgp_types::{AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::sync::{RwLock, mpsc};
use tokio_stream::StreamExt as _;
use tonic::Request;

use super::{PeerEventStream, PeerServiceImpl, proto};
use crate::DaemonState;
use proto::{PeerEventType, WatchPeersRequest, peer_service_server::PeerService};

/// Well past the 1,024 signals the channel holds.
const CHANGES: u32 = 5_000;

const UP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const IDLE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
/// Removed to end a count, one after the other.
const LAST: [Ipv4Addr; 2] = [Ipv4Addr::new(192, 0, 2, 3), Ipv4Addr::new(192, 0, 2, 4)];

fn establish(s: &mut DaemonState, peer: Ipv4Addr) {
    s.on_established(
        IpAddr::V4(peer),
        peer,
        PeerType::External,
        65002,
        90,
        &[],
        None,
    );
}

fn originate(s: &mut DaemonState, i: u32) {
    let nlri = Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap();
    s.originate_route(
        RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(vec![]))
            .next_hop(NextHop::V4(Ipv4Addr::new(198, 51, 100, 1)))
            .peer_type(PeerType::Local)
            .build(),
    );
}

/// As the event loop does when a removal finishes.
fn remove(s: &mut DaemonState, peer: Ipv4Addr) {
    s.remove_peer(IpAddr::V4(peer));
    let _ = s.peer_tx.send(proto::PeerEvent {
        r#type: PeerEventType::Removed as i32,
        peer: Some(proto::PeerState {
            address: peer.to_string(),
            remote_as: 65002,
            local_as: 65001,
            ..Default::default()
        }),
        daemon_instance_id: String::new(),
    });
}

/// Four peers, one with a session that is sent every route, and a
/// subscriber that has read its snapshot.
async fn watched() -> (Arc<RwLock<DaemonState>>, PeerEventStream) {
    let mut s = super::tests::make_state(
        65001,
        &[
            (UP, 65002),
            (IDLE, 65002),
            (LAST[0], 65002),
            (LAST[1], 65002),
        ],
    );
    establish(&mut s, UP);
    let state = Arc::new(RwLock::new(s));
    let svc = PeerServiceImpl {
        state: Arc::clone(&state),
        cmd_tx: mpsc::channel(1).0,
        stop_senders: Arc::new(Mutex::new(HashMap::new())),
    };
    let mut stream = svc
        .watch_peers(Request::new(WatchPeersRequest {}))
        .await
        .unwrap()
        .into_inner();
    while next(&mut stream).await.0 != PeerEventType::EndInitial {}
    (state, stream)
}

/// The next event; an error, such as `DATA_LOSS`, fails the test.
async fn next(stream: &mut PeerEventStream) -> (PeerEventType, proto::PeerState) {
    let e = tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .expect("the stream stalled")
        .expect("the stream ended")
        .expect("the stream failed");
    let kind = PeerEventType::try_from(e.r#type).unwrap();
    (kind, e.peer.unwrap_or_default())
}

/// Every event still to come, up to a removal this causes. Twice, because the
/// removals of one read are sent before its changes: the second is not in a
/// read with what came before.
async fn rest(
    state: &Arc<RwLock<DaemonState>>,
    stream: &mut PeerEventStream,
) -> Vec<(PeerEventType, proto::PeerState)> {
    let mut events = Vec::new();
    for last in LAST {
        remove(&mut *state.write().await, last);
        loop {
            let e = next(stream).await;
            if e.0 == PeerEventType::Removed && e.1.address == last.to_string() {
                break;
            }
            events.push(e);
        }
    }
    events
}

/// The issue's case. One peer's advertised count changed, once as far as this
/// reader can tell; the others' states did not.
#[tokio::test]
async fn route_changes_do_not_cut_a_subscriber_off() {
    let (state, mut stream) = watched().await;
    {
        let mut s = state.write().await;
        for i in 0..CHANGES {
            originate(&mut s, i);
        }
    }

    let (kind, peer) = next(&mut stream).await;
    assert_eq!(kind, PeerEventType::Changed);
    assert_eq!(peer.address, UP.to_string());
    assert_eq!(peer.prefixes_advertised, CHANGES);

    let more = rest(&state, &mut stream).await;
    assert!(more.is_empty(), "{more:?}");
}

/// A signal with nothing changed behind it sends nothing.
#[tokio::test]
async fn a_signal_without_a_change_sends_nothing() {
    let (state, mut stream) = watched().await;
    let signal = super::peer_event(PeerEventType::Changed, None);
    state.read().await.peer_tx.send(signal).unwrap();
    let events = rest(&state, &mut stream).await;
    assert!(events.is_empty(), "{events:?}");
}

/// A session that is lost and comes back before the subscriber reads leaves
/// every field as it was. It is still a change.
#[tokio::test]
async fn a_session_that_came_back_is_a_change() {
    let (state, mut stream) = watched().await;
    {
        let mut s = state.write().await;
        s.on_terminated(
            IpAddr::V4(UP),
            ironbgp_session::transport::TerminationReason::Unclean,
            true,
        );
        establish(&mut s, UP);
    }
    let events = rest(&state, &mut stream).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].1.address, UP.to_string());
}

/// A removal whose own signal the channel dropped is still sent, once, with
/// the peer's identity.
#[tokio::test]
async fn a_removal_is_sent_though_its_signal_was_lost() {
    let (state, mut stream) = watched().await;
    {
        let mut s = state.write().await;
        remove(&mut s, IDLE);
        for i in 0..CHANGES {
            originate(&mut s, i);
        }
    }
    let (kind, peer) = next(&mut stream).await;
    assert_eq!(kind, PeerEventType::Removed);
    assert_eq!(
        peer,
        proto::PeerState {
            address: IDLE.to_string(),
            remote_as: 65002,
            local_as: 65001,
            ..Default::default()
        }
    );
    let events = rest(&state, &mut stream).await;
    let kinds: Vec<_> = events.iter().map(|e| (e.0, &*e.1.address)).collect();
    assert_eq!(kinds, [(PeerEventType::Changed, "192.0.2.1")]);
}

/// A peer removed and added again before the subscriber reads: it is told in
/// that order, so it ends with the peer.
#[tokio::test]
async fn a_peer_added_again_is_sent_after_its_removal() {
    let (state, mut stream) = watched().await;
    {
        let mut s = state.write().await;
        remove(&mut s, IDLE);
        let again = super::tests::peer_config(IDLE, 65002);
        assert!(s.add_peer(&again, mpsc::channel(64).0));
        establish(&mut s, IDLE);
    }
    let events = rest(&state, &mut stream).await;
    let kinds: Vec<_> = events.iter().map(|e| (e.0, &*e.1.address)).collect();
    assert_eq!(
        kinds,
        [
            (PeerEventType::Removed, "192.0.2.2"),
            (PeerEventType::Changed, "192.0.2.2"),
        ]
    );
}
