//! RFC 4724 §5's Established-state collision override, over real TCP (#531):
//! when it replaces the Established session, and when the new connection is
//! closed instead.
//!
//! Expectations come from the RFC text (fetched from
//! <https://www.rfc-editor.org/rfc/rfc4724.txt> on 2026-12-15; RFC 8538, the
//! only RFC updating it, does not change §3 or §5), not from what the code did:
//!
//! - §5, Established: "If the Graceful Restart Capability with one or more
//!   AFIs/SAFIs has not been received for the session, then in response to
//!   ... Event 16 or Event 17, the second connection SHALL be tracked until it
//!   sends an OPEN message." That is RFC 4271 §6.8's rule: "a connection
//!   collision with an existing BGP connection that is in the Established
//!   state causes closing of the newly created connection". "However, if the
//!   Graceful Restart Capability with one or more AFIs/SAFIs has been
//!   received for the session, then in response to Event 16 or Event 17 the
//!   local system ... drops the TCP connection associated with the
//!   ESTABLISHED session".
//! - §3: "If more than one instance of the Graceful Restart Capability is
//!   carried in the capability advertisement, the receiver of the
//!   advertisement MUST ignore all but the last instance". And "When a sender
//!   of this capability does not include any <AFI, SAFI> in the capability,
//!   it means that the sender is not capable of preserving its forwarding
//!   state during BGP restart, but supports procedures for the Receiving
//!   Speaker".
//!
//! The override also needs the new connection's OPEN to carry the session's
//! BGP Identifier, a local choice older than #531 (`RFC_AUDIT.md`, §5).
//!
//! Negative control: `Mutant::CollisionOverrideOnAnyGracefulRestart` (any
//! instance counts, families ignored, as before #531) fails
//! `a_new_connection_is_closed_unless_the_last_instance_lists_a_family` at the
//! close of the new connection.

use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};

use super::*;
use crate::message::{GracefulRestartFamily, PathAttribute, UpdateMessage};
use ironbgp_types::{AfiSafi, AsPath, Asn, Origin};

const PEER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const STEP: Duration = Duration::from_secs(1);

/// A Graceful Restart capability listing `families`.
fn gr(families: &[AfiSafi]) -> Capability {
    Capability::GracefulRestart {
        restart_flags: 0,
        restart_time: 120,
        families: families
            .iter()
            .map(|&afi_safi| GracefulRestartFamily {
                afi_safi,
                forwarding_preserved: false,
            })
            .collect(),
    }
}

/// The peer's OPEN, with BGP Identifier [`PEER_ID`] and `extra` capabilities.
fn open_with(extra: &[Capability]) -> BgpMessage {
    let mut open = peer_open();
    if let BgpMessage::Open(ref mut o) = open {
        o.bgp_id = PEER_ID;
        o.capabilities.extend_from_slice(extra);
    }
    open
}

/// A session Established over real TCP with a peer whose OPEN carried
/// `extra`, the peer's end of its connection, and the metrics it records.
async fn established(extra: &[Capability]) -> (SpawnedSessionHandle, FramedBgpTransport) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = test_config();
    config.peer_addr = listener.local_addr().unwrap();
    let mut handle = spawn(config);
    handle.start().await;
    let (stream, _) = listener.accept().await.unwrap();
    let mut existing_peer = FramedBgpTransport::from_stream(stream);
    let ours = tokio::time::timeout(STEP, existing_peer.recv())
        .await
        .expect("timed out waiting for our OPEN");
    assert!(matches!(ours, Some(Ok(BgpMessage::Open(_)))), "{ours:?}");
    existing_peer.send(open_with(extra)).await.unwrap();
    let ka = tokio::time::timeout(STEP, existing_peer.recv())
        .await
        .expect("timed out waiting for our KEEPALIVE");
    assert!(matches!(ka, Some(Ok(BgpMessage::Keepalive))), "{ka:?}");
    existing_peer.send(BgpMessage::Keepalive).await.unwrap();
    let event = tokio::time::timeout(STEP, handle.next_event())
        .await
        .expect("timed out waiting for Established")
        .expect("session ended before Established");
    assert!(matches!(event, SessionEvent::Established(_)), "{event:?}");
    (handle, existing_peer)
}

/// A second connection from the same peer, with its OPEN (same identifier,
/// same capabilities) already sent, handed to the session.
async fn reconnect(handle: &SpawnedSessionHandle, extra: &[Capability]) -> FramedBgpTransport {
    let (incoming, mut candidate_peer) = candidate_pair().await;
    candidate_peer.send(open_with(extra)).await.unwrap();
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(incoming))
        .await
        .unwrap();
    candidate_peer
}

/// How many times the override replaced a session, by `snapshotter`.
fn overrides(snapshotter: &Snapshotter) -> u64 {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(key, _, _, value)| match value {
            DebugValue::Counter(n)
                if key.key().name() == "ironbgp_session_gr_collision_override_total" =>
            {
                Some(n)
            }
            _ => None,
        })
        .sum()
}

/// An announcement a peer may send: the mandatory attributes and one prefix.
fn announcement_from_peer() -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
            PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
        ],
        announced: vec![Nlri::new(Ipv4Addr::new(198, 51, 100, 0), 24).unwrap()],
    }
}

/// The cases where §5's condition does not hold: the new connection is
/// closed (RFC 4271 §6.8), the Established session carries on over its own
/// connection, and nothing is counted.
async fn a_new_connection_is_closed_unless_the_last_instance_lists_a_family() {
    for (case, extra) in [
        ("a helper only: no family (§3)", vec![gr(&[])]),
        (
            "the last instance lists none (§3: ignore all but the last)",
            vec![gr(&[AfiSafi::IPV4_UNICAST]), gr(&[])],
        ),
    ] {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _metrics = metrics::set_default_local_recorder(&recorder);
        let (mut handle, mut existing_peer) = established(&extra).await;
        let mut candidate_peer = reconnect(&handle, &extra).await;

        // Closed: no OPEN (or anything else) is ever sent on it.
        let next = tokio::time::timeout(STEP, candidate_peer.recv())
            .await
            .unwrap_or_else(|_| {
                panic!("{case}: the new connection was neither closed nor answered")
            });
        assert!(
            !matches!(next, Some(Ok(_))),
            "{case}: RFC 4724 §5 / RFC 4271 §6.8: the new connection is closed, got {next:?}"
        );

        // The session is still the one on the existing connection: the next
        // event is the peer's UPDATE on it, not a termination.
        existing_peer
            .send(BgpMessage::Update(announcement_from_peer()))
            .await
            .unwrap();
        let event = tokio::time::timeout(STEP, handle.next_event())
            .await
            .unwrap_or_else(|_| panic!("{case}: timed out waiting for the UPDATE"))
            .unwrap_or_else(|| panic!("{case}: session ended"));
        assert!(
            matches!(event, SessionEvent::RouteUpdate(_)),
            "{case}: the Established session must carry on, got {event:?}"
        );
        assert_eq!(overrides(&snapshotter), 0, "{case}: counted an override");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_new_connection_from_a_peer_without_a_listed_family_is_closed() {
    a_new_connection_is_closed_unless_the_last_instance_lists_a_family().await;
}

/// The mutant is thread-local: the session task runs on this thread
/// (current-thread runtime, `TESTING_LESSONS.md` entry 22).
#[tokio::test(flavor = "current_thread")]
async fn negative_control_collision_override_on_any_graceful_restart() {
    let _mutant =
        crate::mutants::activate(crate::mutants::Mutant::CollisionOverrideOnAnyGracefulRestart);
    // A local task: the metrics guard the check holds is not `Send`.
    let failed = tokio::task::LocalSet::new()
        .run_until(async {
            tokio::task::spawn_local(
                a_new_connection_is_closed_unless_the_last_instance_lists_a_family(),
            )
            .await
        })
        .await
        .expect_err("the check passed with the override on any instance");
    let panic = failed.into_panic();
    let message = panic.downcast_ref::<String>().map_or("", String::as_str);
    assert!(
        message.contains("a helper only") && message.contains("the new connection is closed"),
        "failed at another assertion: {message}"
    );
}

/// §5's condition holds on the last instance even when an earlier one lists
/// no family: the new connection replaces the session, with no NOTIFICATION
/// on the old one (§4.2), reaches Established, and the override is counted
/// once for the peer.
#[tokio::test(flavor = "current_thread")]
async fn the_override_follows_the_last_instance_and_is_counted() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let extra = [gr(&[]), gr(&[AfiSafi::IPV4_UNICAST])];
    let (mut handle, mut existing_peer) = established(&extra).await;
    let mut candidate_peer = reconnect(&handle, &extra).await;

    let closed = tokio::time::timeout(STEP, existing_peer.recv())
        .await
        .expect("timed out waiting for the old connection to close");
    assert!(
        closed.is_none(),
        "RFC 4724 §4.2: the old connection is closed with no NOTIFICATION, got {closed:?}"
    );
    let event = tokio::time::timeout(STEP, handle.next_event())
        .await
        .expect("timed out waiting for Terminated")
        .expect("session ended");
    assert!(
        matches!(event, SessionEvent::Terminated(TerminationReason::Unclean)),
        "{event:?}"
    );
    let ours = tokio::time::timeout(STEP, candidate_peer.recv())
        .await
        .expect("timed out waiting for our OPEN on the new connection");
    assert!(matches!(ours, Some(Ok(BgpMessage::Open(_)))), "{ours:?}");
    let ka = tokio::time::timeout(STEP, candidate_peer.recv())
        .await
        .expect("timed out waiting for our KEEPALIVE on the new connection");
    assert!(matches!(ka, Some(Ok(BgpMessage::Keepalive))), "{ka:?}");
    candidate_peer.send(BgpMessage::Keepalive).await.unwrap();
    let event = tokio::time::timeout(STEP, handle.next_event())
        .await
        .expect("timed out waiting for Established on the new connection")
        .expect("session ended");
    assert!(matches!(event, SessionEvent::Established(_)), "{event:?}");
    assert_eq!(overrides(&snapshotter), 1);
}
