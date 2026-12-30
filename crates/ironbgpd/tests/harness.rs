//! Tests of the test harness in `common`, where a fault would show up as a
//! flaky daemon test rather than as a failure of its own.

mod common;

use std::{
    io::ErrorKind,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
};

use common::*;

/// #327: while [`RoutePeer::take_over`] completes the handshake, nothing else
/// can take the peer's port, and the peer still listens on it for the daemon's
/// next start.
///
/// The intruder binds the port in the window in which the old harness had
/// closed it. There it succeeded, and the harness then panicked binding the
/// port again ("Address already in use"); here the bind must fail.
#[tokio::test]
async fn a_route_peer_keeps_its_port_through_a_take_over() {
    let peer = RoutePeer::bind().await;
    let site = peer.site("");
    let daemon = site.start().await;

    let mut intruder = None;
    let dialled = peer.dialled().await;
    let mut session = peer
        .take_over_with(dialled, &daemon, || {
            intruder = Some(std::net::TcpListener::bind((ROUTE_PEER, peer.port())));
        })
        .await;
    let taken = intruder.expect("called in the window");
    assert_eq!(
        taken.as_ref().map_err(std::io::Error::kind).err(),
        Some(ErrorKind::AddrInUse),
        "another socket took the peer's port during the handshake: {taken:?}"
    );
    session.initial_update().await;
    daemon.kill();

    // The daemon's next start dials the same port, and the session comes up.
    let daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    session.initial_update().await;
}

/// Ports chosen together are distinct, and none is in use on IPv6 alone.
#[test]
fn free_ports_are_distinct_and_free_on_both_families() {
    // Ports held on IPv6 alone that the kernel may hand out on IPv4.
    let held: Vec<_> = (0..32)
        .filter_map(|_| {
            let v6 =
                socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).ok()?;
            v6.set_only_v6(true).ok()?;
            v6.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0).into())
                .ok()?;
            v6.listen(1).ok()?;
            let port = v6.local_addr().ok()?.as_socket()?.port();
            Some((v6, port))
        })
        .collect();

    for _ in 0..50 {
        let ports: [u16; 4] = free_ports();
        let distinct: std::collections::BTreeSet<_> = ports.iter().collect();
        assert_eq!(distinct.len(), ports.len(), "{ports:?}");
        for port in ports {
            assert!(
                held.iter().all(|&(_, p)| p != port),
                "{port} is held on IPv6"
            );
        }
    }
}

/// #253: a dial to a [`ClosedPort`] is refused at once, on every platform.
/// Where it is [reserved](ClosedPort::RESERVED) (Linux), nothing else can take
/// the port and answer such a dial, as it can a released [`free_port`].
///
/// The intruders bind as a daemon's or a peer's listener does, with
/// `SO_REUSEADDR` (tokio sets it on Unix). The dial is bounded so that a
/// platform that drops the SYN, as macOS does for a bound port with no
/// listener, fails here instead of waiting through the retransmissions.
#[tokio::test]
async fn a_closed_port_stays_closed() {
    let closed = ClosedPort::bind();
    let port = closed.port();

    if ClosedPort::RESERVED {
        for intruder in [
            tokio::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await,
            tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await,
        ] {
            assert_eq!(
                intruder.as_ref().map_err(std::io::Error::kind).err(),
                Some(ErrorKind::AddrInUse),
                "another socket took the closed port: {intruder:?}"
            );
        }
    }
    let dialled = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)),
    )
    .await
    .expect("a dial to the closed port was neither refused nor answered: the SYN was dropped");
    assert_eq!(
        dialled.as_ref().map_err(std::io::Error::kind).err(),
        Some(ErrorKind::ConnectionRefused),
        "{dialled:?}"
    );
}

/// A shell in the daemon's place: it logs `line`, then runs `then`. Its log is
/// a FIFO, so it gets past the logging only when `drop` reads that, however
/// the two are scheduled.
#[cfg(unix)]
fn stand_in(dir: &std::path::Path, line: &str, then: &str) -> Daemon {
    let log = dir.join("daemon.log");
    let made = std::process::Command::new("mkfifo")
        .arg(&log)
        .status()
        .unwrap();
    assert!(made.success());
    let child = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(r#"echo "$1" > "$2"; {then}"#))
        .args(["sh", line])
        .arg(&log)
        .arg(dir.join("done"))
        .spawn()
        .unwrap();
    Daemon {
        child,
        client: ironbgp_client::IronbgpClient::connect("http://127.0.0.1:1".to_owned()).unwrap(),
        grpc_port: 0,
        bgp_port: 0,
        metrics_port: 0,
        health_port: 0,
        log,
        metrics_closed: None,
    }
}

/// The harness gives up on a start as soon as the daemon's log says that a
/// port was taken, and the daemon may be ending for that same reason. Killed
/// then, it left a coverage profile cut short, and the coverage job failed
/// with every test passed ("file header is corrupt").
#[cfg(unix)]
#[tokio::test]
async fn a_daemon_that_is_ending_by_itself_is_left_to_finish() {
    for line in [
        "ERROR ironbgpd::supervision: startup failed reason=\"no_bgp_listener\"",
        "ERROR ironbgpd: ironbgpd exiting failure=x",
    ] {
        let dir = tempfile::tempdir().unwrap();
        // The sleep decides nothing here: it is there to be cut short.
        drop(stand_in(dir.path(), line, r#"sleep 0.5; : > "$3""#));
        assert!(dir.path().join("done").exists(), "cut short after {line:?}");
    }

    // Any other is killed at once: a running daemon would never end.
    let dir = tempfile::tempdir().unwrap();
    let daemon = stand_in(
        dir.path(),
        "INFO ironbgpd::grpc: listening",
        "exec sleep 600",
    );
    let start = std::time::Instant::now();
    drop(daemon);
    assert!(start.elapsed() < common::TIMEOUT, "waited for");
}

/// A failed test prints the end of the daemon's log, and says what it left out.
#[test]
fn a_failed_test_prints_the_end_of_the_log() {
    assert_eq!(
        common::last_lines("a\nb\nc\n", 2),
        "--- the daemon's log (1 earlier lines left out) ---\nb\nc"
    );
    assert_eq!(
        common::last_lines("a\nb\n", 2),
        "--- the daemon's log (0 earlier lines left out) ---\na\nb"
    );
}
