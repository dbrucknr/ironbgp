//! What a peer is sent as NEXT_HOP for a route given to `OriginateRoute`, seen
//! at the receiving end of a real session (#280, ADR-018).
//!
//! RFC 4271 section 5.1.3, on the NEXT_HOP of a route an eBGP peer is sent:
//! the speaker's own address on the session is the default, a "third party"
//! address needs the peer to share a subnet with it, and "a route originated by
//! a BGP speaker SHALL NOT be advertised to a peer using an address of that
//! peer as NEXT_HOP". Toward an iBGP peer the next hop is not changed.
//!
//! The mock peers here sit at 127.0.0.1, which is also the daemon's end of the
//! session, so the daemon's own address and the peer's are the same: that is
//! how the SHALL NOT case is reached without a second loopback address. The
//! test that needs the daemon's address to differ from the peer's uses a
//! [`RoutePeer`], at 127.0.0.2 (see `common`).

mod common;

use common::*;
use pathvector_client::{
    DaemonClient as _,
    error::ClientError,
    types::{NextHopRequirement, OriginatedNextHop, SessionState},
};
use pathvector_session::message::{PathAttribute, UpdateMessage};
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

/// The next hop the daemon gave the first prefix announced, in a v4 UPDATE.
fn next_hop_of(update: &UpdateMessage) -> Option<Ipv4Addr> {
    update.attributes.iter().find_map(|a| match a {
        PathAttribute::NextHop(next_hop) => Some(*next_hop),
        _ => None,
    })
}

/// Reads until `prefix` is announced, and returns the NEXT_HOP it came with.
async fn next_hop_announced(session: &mut Session, prefix: &str) -> Ipv4Addr {
    loop {
        let update = session.next_update().await;
        if update.announced.iter().any(|p| p.to_string() == prefix) {
            return next_hop_of(&update).expect("an announcement carries a NEXT_HOP");
        }
    }
}

/// Waits until the daemon counts the session established, which is when an
/// exact next hop is checked against it.
async fn wait_established(daemon: &mut Daemon, address: IpAddr) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let peers = daemon.client.list_peers().await.unwrap();
        if peers
            .iter()
            .any(|p| p.address == address && p.session_state == SessionState::Established)
        {
            return;
        }
        assert!(Instant::now() < deadline, "{address} never established");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn exact(prefix: &str) -> pathvector_client::types::OriginateRouteParams {
    pathvector_client::types::OriginateRouteParams {
        next_hop_requirement: NextHopRequirement::Exact,
        ..route(prefix)
    }
}

fn status_code(error: &ClientError) -> tonic::Code {
    let ClientError::Rpc(status) = error else {
        panic!("expected an RPC status, got {error:?}");
    };
    status.code()
}

/// A peer set to `preserve` is sent the next hop the route was originated
/// with, and the response and the listing say so.
///
/// Section 5.1.3 allows a "third party" next hop toward an eBGP peer that
/// shares a subnet with it, so this is a configured deviation: what is asserted
/// is the received NEXT_HOP, not that the RFC requires it.
#[tokio::test]
async fn a_preserving_ebgp_peer_receives_the_originated_next_hop() {
    let peer = FakePeer::bind().await;
    let site =
        Site::new(peer.table("export_default = \"accept\"\noriginated_next_hop_v4 = \"preserve\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;
    wait_established(&mut daemon, LOOPBACK).await;

    let advertised = daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();

    assert_eq!(
        next_hop_announced(&mut session, "198.51.100.0/24").await,
        Ipv4Addr::new(192, 0, 2, 1),
        "the NEXT_HOP the peer received"
    );
    assert_eq!(
        advertised
            .iter()
            .map(|a| (a.peer_address, a.next_hop))
            .collect::<Vec<_>>(),
        vec![(LOOPBACK, ip("192.0.2.1"))],
        "the response says what the peer was sent"
    );
    let listed = daemon.client.originated_routes().await.unwrap().routes;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].advertised_next_hops, advertised);
    let state = daemon.client.get_peer(LOOPBACK).await.unwrap();
    assert_eq!(state.originated_next_hop_v4, OriginatedNextHop::Preserve);
    assert_eq!(state.originated_next_hop_v6, OriginatedNextHop::Rewrite);
}

/// RFC 4271 section 5.1.3, SHALL NOT: with the default rewrite the next hop
/// toward this peer would be the daemon's own address, which here is the
/// peer's address too, so the route is not sent, and the response does not
/// list the peer.
#[tokio::test]
async fn the_default_never_sends_a_peer_its_own_address() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table("export_default = \"accept\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;
    wait_established(&mut daemon, LOOPBACK).await;

    let advertised = daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();

    assert!(
        session.announced_while_quiet().await.is_empty(),
        "a peer was sent its own address as NEXT_HOP"
    );
    assert!(advertised.is_empty(), "{advertised:?}");
}

/// An exact next hop that an established peer would not be sent is refused,
/// and nothing is originated: a successful call never means the peer was sent
/// this route with another next hop.
#[tokio::test]
async fn an_exact_next_hop_an_established_peer_would_not_get_is_refused() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table("export_default = \"accept\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;
    wait_established(&mut daemon, LOOPBACK).await;

    let error = daemon
        .client
        .originate_route(exact("198.51.100.0/24"))
        .await
        .expect_err("the default rewrite cannot honour an exact next hop");

    assert_eq!(
        status_code(&error),
        tonic::Code::FailedPrecondition,
        "{error}"
    );
    assert!(
        error.to_string().contains("127.0.0.1"),
        "the refusal names the peer: {error}"
    );
    assert_eq!(daemon.originated().await.1, Vec::<String>::new());
    assert!(session.announced_while_quiet().await.is_empty());
}

/// The same request is honoured toward a peer set to `preserve`, and the peer
/// receives exactly the next hop that was asked for.
#[tokio::test]
async fn an_exact_next_hop_is_received_by_a_preserving_peer() {
    let peer = FakePeer::bind().await;
    let site =
        Site::new(peer.table("export_default = \"accept\"\noriginated_next_hop_v4 = \"preserve\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept().await;
    session.initial_update().await;
    wait_established(&mut daemon, LOOPBACK).await;

    let advertised = daemon
        .client
        .originate_route(exact("198.51.100.0/24"))
        .await
        .unwrap();

    assert_eq!(
        next_hop_announced(&mut session, "198.51.100.0/24").await,
        Ipv4Addr::new(192, 0, 2, 1)
    );
    assert_eq!(advertised.len(), 1);
    assert_eq!(advertised[0].next_hop, ip("192.0.2.1"));
    let listed = daemon.client.originated_routes().await.unwrap().routes;
    assert!(listed[0].next_hop_required, "the listing says it is exact");
}

/// RFC 4271 section 5.1.3: toward an iBGP peer the next hop is not changed, so
/// the route is received with the next hop it was originated with by default,
/// and an exact request is honoured.
#[tokio::test]
async fn an_ibgp_peer_receives_the_originated_next_hop_by_default() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table_as(65001, ""));
    let mut daemon = site.start().await;
    let mut session = peer.accept_as(65001).await;
    session.initial_update().await;
    wait_established(&mut daemon, LOOPBACK).await;

    let advertised = daemon
        .client
        .originate_route(exact("198.51.100.0/24"))
        .await
        .unwrap();

    assert_eq!(
        next_hop_announced(&mut session, "198.51.100.0/24").await,
        Ipv4Addr::new(192, 0, 2, 1)
    );
    assert_eq!(advertised.len(), 1);
    assert_eq!(advertised[0].next_hop, ip("192.0.2.1"));
}

/// `preserve` changes nothing toward an iBGP peer, which keeps the next hop
/// anyway.
#[tokio::test]
async fn preserve_toward_an_ibgp_peer_is_the_same_as_the_default() {
    let peer = FakePeer::bind().await;
    let site = Site::new(peer.table_as(65001, "originated_next_hop_v4 = \"preserve\""));
    let mut daemon = site.start().await;
    let mut session = peer.accept_as(65001).await;
    session.initial_update().await;
    wait_established(&mut daemon, LOOPBACK).await;

    daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();

    assert_eq!(
        next_hop_announced(&mut session, "198.51.100.0/24").await,
        Ipv4Addr::new(192, 0, 2, 1)
    );
}

/// The default toward an eBGP peer whose address is not the daemon's: the
/// NEXT_HOP is the daemon's address on the session, not the one the route was
/// originated with (RFC 4271 section 5.1.3). Needs a second loopback address.
#[tokio::test]
async fn the_default_gives_an_ebgp_peer_the_daemons_address() {
    let peer = RoutePeer::bind().await;
    let site = peer.site("export_default = \"accept\"");
    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    session.initial_update().await;
    wait_established(&mut daemon, ROUTE_PEER).await;

    let advertised = daemon
        .client
        .originate_route(route("198.51.100.0/24"))
        .await
        .unwrap();

    assert_eq!(
        next_hop_announced(&mut session, "198.51.100.0/24").await,
        Ipv4Addr::LOCALHOST,
        "the daemon's end of the session, not 192.0.2.1"
    );
    assert_eq!(advertised.len(), 1);
    assert_eq!(advertised[0].next_hop, LOOPBACK);

    // And a request for exactly 192.0.2.1 is refused.
    let error = daemon
        .client
        .originate_route(exact("203.0.113.0/24"))
        .await
        .expect_err("the rewrite cannot give 192.0.2.1");
    assert_eq!(
        status_code(&error),
        tonic::Code::FailedPrecondition,
        "{error}"
    );
    assert!(
        !session
            .announced_while_quiet()
            .await
            .contains("203.0.113.0/24"),
        "nothing was announced for the refused route"
    );
}
