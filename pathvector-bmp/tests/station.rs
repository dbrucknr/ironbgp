//! The station over real TCP: a router connects, streams BMP, and the
//! station's per-peer Adj-RIB-In follows.

mod common;

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use common::*;
use pathvector_bmp::message::PeerType;
use pathvector_bmp::monitor::{Event, PeerKey};
use pathvector_bmp::{Station, StationConfig, StationEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);

async fn start(
    config: StationConfig,
) -> (Station, std::net::SocketAddr, mpsc::Receiver<StationEvent>) {
    let (tx, rx) = mpsc::channel(256);
    let station = Station::with_events(config, tx);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let serving = station.clone();
    tokio::spawn(async move { serving.serve(listener).await });
    (station, addr, rx)
}

async fn next_matching(
    rx: &mut mpsc::Receiver<StationEvent>,
    mut pred: impl FnMut(&StationEvent) -> bool,
) -> StationEvent {
    timeout(WAIT, async {
        loop {
            let ev = rx.recv().await.expect("station events channel open");
            if pred(&ev) {
                return ev;
            }
        }
    })
    .await
    .expect("event within timeout")
}

#[tokio::test]
async fn a_router_session_builds_and_drops_its_adj_rib_in() {
    let (station, addr, mut rx) = start(StationConfig::default()).await;
    let mut router = TcpStream::connect(addr).await.unwrap();
    let router_addr = router.local_addr().unwrap();

    let peer = Peer::v4([198, 51, 100, 1], 64501);
    let mut stream = initiation("Example OS", "rtr1");
    stream.extend(simple_peer_up(&peer));
    stream.extend(route_monitoring(
        &peer,
        &announce_v4(64501, &[([203, 0, 113, 0], 24), ([10, 1, 0, 0], 16)]),
    ));
    stream.extend(route_monitoring(&peer, &update(&[], &[], &[])));
    // Split mid-message: framing must not depend on read boundaries.
    let (first, second) = stream.split_at(stream.len() / 2 + 3);
    router.write_all(first).await.unwrap();
    router.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    router.write_all(second).await.unwrap();

    next_matching(&mut rx, |e| {
        matches!(
            e,
            StationEvent::Message {
                event: Event::EndOfRib { .. },
                ..
            }
        )
    })
    .await;

    let key = PeerKey::Peer {
        peer_type: PeerType::Global,
        distinguisher: 0,
        address: IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)),
    };
    let (sys_name, route_count) = station
        .with_router(router_addr, |m| {
            (
                m.initiation()
                    .and_then(pathvector_bmp::message::Initiation::sys_name),
                m.peer(&key)
                    .and_then(|p| p.adj_rib_in())
                    .map(pathvector_bmp::RibView::len),
            )
        })
        .expect("router session open");
    assert_eq!(sys_name.as_deref(), Some("rtr1"));
    assert_eq!(route_count, Some(2));

    // RFC 7854 §3.3: the session ends when its TCP connection closes; a new
    // one re-sends everything, so this one's state is dropped.
    drop(router);
    next_matching(&mut rx, |e| matches!(e, StationEvent::Disconnected { .. })).await;
    assert!(station.with_router(router_addr, |_| ()).is_none());
}

#[tokio::test]
async fn the_station_closes_the_connection_after_termination() {
    // RFC 7854 §4.5: "the monitoring station MUST close the TCP session
    // after receiving a termination message."
    let (_station, addr, mut rx) = start(StationConfig::default()).await;
    let mut router = TcpStream::connect(addr).await.unwrap();
    let mut stream = initiation("Example OS", "rtr1");
    stream.extend(termination(0));
    router.write_all(&stream).await.unwrap();

    let mut buf = [0u8; 16];
    let n = timeout(WAIT, router.read(&mut buf)).await.unwrap().unwrap();
    assert_eq!(n, 0, "station sent data or did not close");
    next_matching(&mut rx, |e| {
        matches!(e, StationEvent::Disconnected { error: None, .. })
    })
    .await;
}

#[tokio::test]
async fn a_router_not_in_the_allowlist_is_refused() {
    // RFC 7854 §11: implementations "SHOULD require manual configuration of
    // the monitored and monitoring devices".
    let (station, addr, mut rx) = start(StationConfig {
        allowed_routers: Some(vec!["192.0.2.1".parse().unwrap()]),
        ..StationConfig::default()
    })
    .await;
    let mut router = TcpStream::connect(addr).await.unwrap();
    let _ = router.write_all(&initiation("Example OS", "rtr1")).await;
    next_matching(&mut rx, |e| matches!(e, StationEvent::Refused { .. })).await;
    let mut buf = [0u8; 1];
    let n = timeout(WAIT, router.read(&mut buf))
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(n, 0);
    assert!(station.routers().is_empty());
}

#[tokio::test]
async fn an_invalid_version_ends_the_session_with_an_error() {
    let (_station, addr, mut rx) = start(StationConfig::default()).await;
    let mut router = TcpStream::connect(addr).await.unwrap();
    let mut msg = initiation("Example OS", "rtr1");
    msg[0] = 1;
    router.write_all(&msg).await.unwrap();
    let ev = next_matching(&mut rx, |e| matches!(e, StationEvent::Disconnected { .. })).await;
    let StationEvent::Disconnected { error: Some(e), .. } = ev else {
        panic!("{ev:?}")
    };
    assert!(e.contains("version"), "{e}");
}

#[tokio::test]
async fn an_aborted_session_leaves_no_state() {
    // The state lasts exactly as long as the session (RFC 7854 §3.3), also
    // when the task running it is aborted.
    let (tx, mut rx) = mpsc::channel(64);
    let station = Station::with_events(StationConfig::default(), tx);
    let (mut router, server) = tokio::io::duplex(64 * 1024);
    let addr: std::net::SocketAddr = "192.0.2.1:50000".parse().unwrap();
    let running = station.clone();
    let task = tokio::spawn(async move { running.run_session(addr, server).await });

    let peer = Peer::v4([198, 51, 100, 1], 64501);
    let mut stream = initiation("Example OS", "rtr1");
    stream.extend(simple_peer_up(&peer));
    stream.extend(route_monitoring(
        &peer,
        &announce_v4(64501, &[([203, 0, 113, 0], 24)]),
    ));
    router.write_all(&stream).await.unwrap();
    next_matching(&mut rx, |e| {
        matches!(
            e,
            StationEvent::Message {
                event: Event::RoutesChanged { .. },
                ..
            }
        )
    })
    .await;
    assert_eq!(station.routers(), [addr]);

    task.abort();
    let _ = task.await;
    assert!(station.routers().is_empty());
    assert!(station.with_router(addr, |_| ()).is_none());
}

#[tokio::test]
async fn termination_closes_even_when_the_event_channel_is_full() {
    // RFC 7854 §4.5: the station "MUST close the TCP session after receiving
    // a termination message" — not once a slow consumer makes room.
    let (tx, mut rx) = mpsc::channel(1);
    let station = Station::with_events(StationConfig::default(), tx);
    let (mut router, server) = tokio::io::duplex(64 * 1024);
    let addr: std::net::SocketAddr = "192.0.2.1:50000".parse().unwrap();
    let running = station.clone();
    tokio::spawn(async move { running.run_session(addr, server).await });

    assert!(matches!(
        rx.recv().await,
        Some(StationEvent::Connected { .. })
    ));
    // Initiated fills the one slot; nothing is drained after this.
    let mut stream = initiation("Example OS", "rtr1");
    stream.extend(termination(0));
    router.write_all(&stream).await.unwrap();

    let mut buf = [0u8; 1];
    let n = timeout(WAIT, router.read(&mut buf))
        .await
        .expect("closed")
        .unwrap();
    assert_eq!(n, 0);
    assert!(station.routers().is_empty());
}
