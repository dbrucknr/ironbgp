//! Issue #335, ADR-121: the real daemon reports its sessions to a BMP station.
//!
//! What the station should hear is taken from the other end of the BGP
//! connection: the OPENs as the peer sent and read them, and the ports of its
//! own socket.

mod common;

use std::time::Duration;

use common::*;
use ironbgp_bmp::{
    RouterMonitor,
    message::{BmpMessage, PeerDownReason, TerminationReason},
};
use tokio::{
    io::AsyncReadExt as _,
    net::{TcpListener, TcpStream},
};

/// Reads one BMP message, and checks that a station following the stream stays
/// in sync with it.
async fn next(stream: &mut TcpStream, monitor: &mut RouterMonitor) -> BmpMessage {
    let read = async {
        let mut frame = vec![0; 6];
        stream.read_exact(&mut frame).await.expect("a BMP message");
        let length = u32::from_be_bytes(frame[1..5].try_into().unwrap());
        frame.resize(usize::try_from(length).unwrap(), 0);
        stream.read_exact(&mut frame[6..]).await.unwrap();
        frame
    };
    let frame = tokio::time::timeout(TIMEOUT, read)
        .await
        .expect("no BMP message in time");
    monitor.handle_frame(&frame, &mut vec![]);
    assert_eq!(monitor.out_of_sync(), None);
    BmpMessage::decode(&frame).unwrap()
}

fn station_table(port: u16, extra: &str) -> String {
    format!("[[bmp_station]]\naddress = \"127.0.0.1\"\nport = {port}\n{extra}\n")
}

#[tokio::test]
async fn a_station_follows_a_session_from_its_start_to_the_daemons_end() {
    let station = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = station.local_addr().unwrap().port();
    let peer = FakePeer::bind().await;
    let mut site = Site::new(format!(
        "{}{}",
        peer.table(""),
        station_table(port, "system_name = \"edge router 1\"")
    ));
    site.choose_metrics_port = true;
    let mut daemon = site.start().await;
    let (mut stream, _) = tokio::time::timeout(TIMEOUT, station.accept())
        .await
        .expect("the daemon connects to its station")
        .unwrap();
    let mut monitor = RouterMonitor::new();

    let BmpMessage::Initiation(initiation) = next(&mut stream, &mut monitor).await else {
        panic!("RFC 7854 section 4.3: the Initiation comes first");
    };
    assert_eq!(initiation.sys_name().as_deref(), Some("edge router 1"));

    let mut session = peer.accept().await;
    let socket = session.reader.get_ref();
    let (peer_end, daemon_end) = (socket.local_addr().unwrap(), socket.peer_addr().unwrap());
    let BmpMessage::PeerUp(up) = next(&mut stream, &mut monitor).await else {
        panic!("the session came up");
    };
    assert_eq!(up.peer.address(), Some(peer_end.ip()));
    assert_eq!(up.peer.peer_as, u32::from(PEER_AS));
    assert_eq!(up.remote_port, peer_end.port());
    assert_eq!(up.local_address, daemon_end.ip());
    assert_eq!(up.local_port, daemon_end.port());
    // RFC 7854 §4.10: "The full OPEN message transmitted by the monitored
    // router to its peer", and the one it received.
    assert_eq!(up.sent_open, session.daemon_open);
    assert_eq!(up.received_open.my_as, PEER_AS);
    assert_eq!(up.received_open.bgp_id, up.peer.bgp_id);

    let connected = format!("ironbgpd_bmp_station_connected{{station=\"127.0.0.1:{port}\"}}");
    let value = metric_value(LOOPBACK, daemon.metrics_port, &connected).await;
    assert_eq!(value, Some(1.0));

    session.close_without_notification().await;
    let BmpMessage::PeerDown { reason, .. } = next(&mut stream, &mut monitor).await else {
        panic!("the session ended");
    };
    assert!(
        matches!(reason, PeerDownReason::RemoteNoNotification),
        "{reason:?}"
    );

    daemon.signal("TERM");
    let BmpMessage::Termination(end) = next(&mut stream, &mut monitor).await else {
        panic!("RFC 7854 section 4.5: a Termination before the close");
    };
    assert_eq!(
        end.reason(),
        Some(TerminationReason::AdministrativelyClosed)
    );
    let mut rest = vec![];
    stream.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "nothing follows it: {rest:?}");
    let status = daemon.exit_status(Duration::from_secs(10)).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
}

/// Monitoring that does not work leaves routing alone: the daemon starts, its
/// sessions come up, it stops as fast as ever, and it says what is wrong.
#[tokio::test]
async fn a_station_that_can_not_be_reached_changes_nothing_else() {
    // Held for the whole test, so that nothing else can answer there.
    let closed = ClosedPort::bind();
    let port = closed.port();
    let peer = FakePeer::bind().await;
    let mut site = Site::new(format!("{}{}", peer.table(""), station_table(port, "")));
    site.choose_metrics_port = true;
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;

    let failed = format!(
        "ironbgpd_bmp_station_connections_ended_total\
         {{station=\"127.0.0.1:{port}\",reason=\"connect_failed\"}}"
    );
    let connected = format!("ironbgpd_bmp_station_connected{{station=\"127.0.0.1:{port}\"}}");
    let refused = async {
        while metric_value(LOOPBACK, daemon.metrics_port, &failed).await != Some(1.0) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(TIMEOUT, refused)
        .await
        .expect("the refused connection is counted");
    let value = metric_value(LOOPBACK, daemon.metrics_port, &connected).await;
    assert_eq!(value, Some(0.0));
    assert!(daemon.log_text().contains("no BMP to this station"));

    daemon.signal("TERM");
    session.notification().await;
    assert!(session.closed_by_daemon().await);
    let status = daemon.exit_status(Duration::from_secs(10)).await;
    assert_eq!(status.code(), Some(0), "{}", daemon.log_text());
    assert!(!daemon.log_text().contains("BMP station did not take"));
}
