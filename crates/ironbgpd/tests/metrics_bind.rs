//! Issue #307: `/metrics` is served where `[daemon] metrics_address` says, and
//! on loopback when it says nothing.
//!
//! The real `ironbgpd` runs and is dialled at two addresses of this host:
//! loopback and another, one that only a listener bound to it (or to the
//! wildcard) answers. A daemon bound to loopback that is still reachable at the
//! other address, or one bound to the other that is not reachable at loopback,
//! fails here; and each "not reachable" is checked against a daemon that is
//! reachable at the same address, so that an address this host does not have
//! cannot make the check pass.
//!
//! Needs `127.0.0.2` (always there on Linux; on macOS after
//! `sudo ifconfig lo0 alias 127.0.0.2 up`). The other address is the one
//! traffic to the outside leaves from where there is one, and `127.0.0.2`
//! where there is not (an isolated network namespace, a host with only
//! loopback). The tests hold in both: whether a warning is expected follows
//! from the address, not from which of the two was found. `127.0.0.2` is also
//! dialled on its own, so the loopback case is checked on every host.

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
        .find(|ip| *ip != LOOPBACK)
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
    #[cfg(target_os = "linux")]
    if let Ok(another) = TcpListener::bind((address, port)) {
        panic!("another process could listen at {another:?}, and answer for the daemon");
    }
    match TcpStream::connect_timeout(&SocketAddr::new(address, port), Duration::from_secs(3)) {
        Ok(_) => Dial::Connected,
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => Dial::Refused,
        Err(e) => panic!("dial {address}:{port}: {e}, neither connected nor refused"),
    }
}

/// A daemon told to serve at `address`. Where the test then expects a refusal,
/// `closed_at`, no other process can be the one that answers.
async fn start(address: Option<IpAddr>, closed_at: Option<IpAddr>) -> Daemon {
    let mut site = Site::new("");
    site.metrics_closed_at = closed_at;
    site.choose_metrics_port = true;
    site.metrics_address = address;
    // `site` is dropped with its directory once the daemon is, so keep it.
    let daemon = site.start().await;
    std::mem::forget(site);
    daemon
}

/// The warning that says the endpoint can be reached from elsewhere.
const EXPOSED: &str = "which is not a loopback address";

/// `127.0.0.2`, which these tests need whatever [`other_address`] finds.
fn second_loopback() -> IpAddr {
    if let Err(e) = TcpListener::bind((ROUTE_PEER, 0)) {
        panic!(
            "cannot listen on {ROUTE_PEER}: {e}\n\
             On macOS add it first: sudo ifconfig lo0 alias {ROUTE_PEER} up"
        );
    }
    ROUTE_PEER
}

#[tokio::test]
async fn with_no_address_it_is_loopback_only() {
    let other = other_address();
    let daemon = start(None, Some(other)).await;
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
    let daemon = start(Some(Ipv4Addr::UNSPECIFIED.into()), None).await;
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
    let daemon = start(Some(LOOPBACK), Some(other)).await;
    let port = daemon.metrics_port;

    assert!(serves_metrics(LOOPBACK, port).await, "loopback");
    assert_eq!(dial(other, port), Dial::Refused, "{other}");
    assert!(!daemon.log_text().contains(EXPOSED));
    daemon.kill();
}

/// The address set is served and loopback is not. The warning is logged exactly
/// when the address is not loopback: [`other_address`] is an interface address
/// on most hosts and `127.0.0.2` on a host with no route out, and a warning for
/// `127.0.0.2` would be as wrong as none for an interface address.
#[tokio::test]
async fn a_specific_address_is_served_there_and_not_on_loopback() {
    let other = other_address();
    let daemon = start(Some(other), Some(LOOPBACK)).await;
    let port = daemon.metrics_port;

    assert!(serves_metrics(other, port).await, "{other}");
    assert_eq!(dial(LOOPBACK, port), Dial::Refused, "loopback");
    let log = daemon.log_text();
    assert!(log.contains(&format!("{other}:{port}")), "{log}");
    assert_eq!(
        log.contains(EXPOSED),
        !other.is_loopback(),
        "{other} warned about: {log}"
    );
    daemon.kill();
}

/// The fallback of [`other_address`], checked on every host: a loopback address
/// other than `127.0.0.1` is served only there, and it is not exposed, so no
/// warning is logged.
#[tokio::test]
async fn another_loopback_address_is_served_there_without_a_warning() {
    let address = second_loopback();
    let daemon = start(Some(address), Some(LOOPBACK)).await;
    let port = daemon.metrics_port;

    assert!(serves_metrics(address, port).await, "{address}");
    assert_eq!(dial(LOOPBACK, port), Dial::Refused, "loopback");
    let log = daemon.log_text();
    assert!(log.contains(&format!("{address}:{port}")), "{log}");
    assert!(!log.contains(EXPOSED), "{log}");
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
