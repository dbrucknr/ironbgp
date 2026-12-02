//! Issue #307: `/metrics` is served where `[daemon] metrics_address` says, and
//! on loopback when it says nothing.
//!
//! The real `pathvectord` runs and is dialled at two addresses of this host:
//! loopback and another, one that only a listener bound to it (or to the
//! wildcard) answers. A daemon bound to loopback that is still reachable at the
//! other address, or one bound to the other that is not reachable at loopback,
//! fails here; and each "not reachable" is checked against a daemon that is
//! reachable at the same address, so that an address this host does not have
//! cannot make the check pass.
//!
//! Needs an address of this host that is not `127.0.0.1`: an interface address,
//! or `127.0.0.2` (always on Linux; on macOS after
//! `sudo ifconfig lo0 alias 127.0.0.2 up`).

mod common;

use std::{
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    time::Duration,
};

use common::*;

/// Another address of this host, other than `127.0.0.1`. The address traffic to
/// the outside leaves from is preferred: it is what a scraper on another host
/// would dial. `127.0.0.2` serves where there is no route out.
fn other_address() -> IpAddr {
    let outbound = UdpSocket::bind("0.0.0.0:0")
        .and_then(|socket| {
            // Nothing is sent: connecting a datagram socket only picks the route.
            socket.connect("192.0.2.1:9")?;
            socket.local_addr()
        })
        .map(|local| local.ip());
    [outbound.ok(), Some(ROUTE_PEER)]
        .into_iter()
        .flatten()
        .find(|ip| !ip.is_loopback() || *ip != LOOPBACK)
        .filter(|ip| TcpListener::bind((*ip, 0)).is_ok())
        .or_else(|| {
            TcpListener::bind((ROUTE_PEER, 0))
                .is_ok()
                .then_some(ROUTE_PEER)
        })
        .expect(
            "this host has no address but 127.0.0.1; on macOS: \
             sudo ifconfig lo0 alias 127.0.0.2 up",
        )
}

/// How a dial to `address:port` ends.
#[derive(Debug, PartialEq)]
enum Dial {
    Connected,
    Refused,
}

fn dial(address: IpAddr, port: u16) -> Dial {
    match TcpStream::connect_timeout(&SocketAddr::new(address, port), Duration::from_secs(3)) {
        Ok(_) => Dial::Connected,
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => Dial::Refused,
        Err(e) => panic!("dial {address}:{port}: {e}, neither connected nor refused"),
    }
}

async fn start(address: Option<IpAddr>) -> Daemon {
    let mut site = Site::new("");
    site.choose_metrics_port = true;
    site.metrics_address = address;
    // `site` is dropped with its directory once the daemon is, so keep it.
    let daemon = site.start().await;
    std::mem::forget(site);
    daemon
}

/// The warning that says the endpoint can be reached from elsewhere.
const EXPOSED: &str = "which is not a loopback address";

#[tokio::test]
async fn with_no_address_it_is_loopback_only() {
    let other = other_address();
    let daemon = start(None).await;
    let port = daemon.metrics_port;

    assert!(serves_metrics(LOOPBACK, port).await, "loopback");
    assert_eq!(dial(other, port), Dial::Refused, "{other}");
    assert!(
        !daemon.log_text().contains(EXPOSED),
        "{}",
        daemon.log_text()
    );
    daemon.kill();
}

#[tokio::test]
async fn a_wildcard_address_is_reachable_elsewhere_and_warned_about() {
    let other = other_address();
    let daemon = start(Some(Ipv4Addr::UNSPECIFIED.into())).await;
    let port = daemon.metrics_port;

    // The control for the refusals around it: this address does answer.
    assert!(serves_metrics(LOOPBACK, port).await, "loopback");
    assert!(serves_metrics(other, port).await, "{other}");
    let log = daemon.log_text();
    assert!(
        log.contains(EXPOSED) && log.contains(&format!("0.0.0.0:{port}")),
        "{log}"
    );
    daemon.kill();
}

#[tokio::test]
async fn an_explicit_loopback_address_is_loopback_only() {
    let other = other_address();
    let daemon = start(Some(LOOPBACK)).await;
    let port = daemon.metrics_port;

    assert!(serves_metrics(LOOPBACK, port).await, "loopback");
    assert_eq!(dial(other, port), Dial::Refused, "{other}");
    assert!(!daemon.log_text().contains(EXPOSED));
    daemon.kill();
}

#[tokio::test]
async fn a_specific_address_is_served_there_and_not_on_loopback() {
    let other = other_address();
    let daemon = start(Some(other)).await;
    let port = daemon.metrics_port;

    assert!(serves_metrics(other, port).await, "{other}");
    assert_eq!(dial(LOOPBACK, port), Dial::Refused, "loopback");
    let log = daemon.log_text();
    assert!(
        log.contains(EXPOSED) && log.contains(&format!("{other}:{port}")),
        "{log}"
    );
    daemon.kill();
}

#[test]
fn an_address_that_is_not_an_ip_address_stops_the_daemon() {
    let mut site = Site::new("");
    site.choose_metrics_port = true;
    site.daemon_lines = "metrics_address = \"localhost\"".to_owned();
    let out = site.run_to_exit();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("invalid IP address"), "{stderr}");
}
