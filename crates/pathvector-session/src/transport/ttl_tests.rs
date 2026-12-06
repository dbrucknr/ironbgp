//! Issue #338: the session's TTL is on every socket it uses, and RFC 5082
//! GTSM is enforced by the kernel on the wire.
//!
//! Expectations come from RFC 5082 §3 (fetched from
//! <https://www.rfc-editor.org/rfc/rfc5082.txt>), not from the code: a GTSM
//! session's packets "MUST be set to 255", and packets of the session whose
//! TTL is not within range are Dangerous, which an implementation "MAY drop"
//! (this one does, in the kernel). The multi-hop minimum, 256 − hops, is
//! Appendix A's "within a configured number of hops from 255".
//!
//! On loopback a packet is delivered with the TTL it was sent with (no
//! router decrements it), so a client that sets its own `IP_TTL` below 255
//! is, to the receiver, a peer that many hops away. Setting `IP_TTL` and
//! `IP_MINTTL` needs no privilege, so these run in CI.
//!
//! The readback tests read the options back from the kernel with
//! `getsockopt` (`ttl::read_back`) on the very socket the session uses: for
//! an inbound connection, through a duplicate of its descriptor taken before
//! it was handed over.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU8;
use std::time::Duration;

use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{mpsc, oneshot};

use super::link::FramedBgpTransport;
use super::ttl::{self, GtsmHops, SessionTtl};
use super::{
    DEFAULT_CONNECT_RETRY_TIME, Session, SessionCommand, SessionConfig, SessionHandle,
    SpawnedSessionHandle, tcp_connect,
};
use crate::message::{BgpMessage, Capability, OpenMessage};
use crate::transport::tcp_md5::KernelTcpMd5;

type Dial = oneshot::Sender<io::Result<TcpStream>>;

const STEP: Duration = Duration::from_secs(5);
/// How long a dropped segment is given to be (wrongly) accepted. Only ever
/// used beside a positive control that, under the same conditions, succeeds.
const QUIET: Duration = Duration::from_millis(1500);

const V4: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const V6: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);

fn two() -> NonZeroU8 {
    NonZeroU8::new(2).unwrap()
}

fn gtsm(hops: u8) -> SessionTtl {
    SessionTtl::Gtsm(GtsmHops::new(hops).unwrap())
}

/// IPv6 loopback, if this host has it. CI does; a host with IPv6 disabled
/// skips the IPv6 cases and says so.
fn families() -> Vec<IpAddr> {
    if std::net::TcpListener::bind("[::1]:0").is_ok() {
        vec![V4, V6]
    } else {
        eprintln!("no IPv6 loopback: IPv6 cases skipped");
        vec![V4]
    }
}

fn config(peer: IpAddr, ttl: SessionTtl) -> SessionConfig {
    SessionConfig {
        ttl,
        close_drains: crate::transport::CloseDrains::default(),
        local_as: 65001,
        local_bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        hold_time: 90,
        capabilities: vec![Capability::FourByteAsn(65001)],
        required_capabilities: vec![],
        peer_as: Some(65002),
        confederation_member: false,
        public_as: 65001,
        // Never dialled: the test holds every dial.
        peer_addr: SocketAddr::new(peer, 179),
        tcp_md5: None,
        idle_hold: crate::fsm::IdleHoldPolicy::default(),
        connect_retry_time: DEFAULT_CONNECT_RETRY_TIME,
        send_hold_time: crate::fsm::SendHoldTime::default(),
    }
}

fn peer_open() -> BgpMessage {
    BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65002,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 2),
        capabilities: vec![Capability::FourByteAsn(65002)],
    })
}

/// A session in Connect, its outbound dial held by the test, so that an
/// inbound connection is adopted (RFC 4271 §8.2.2 Connect, Event 17).
async fn passive_session(peer: IpAddr, ttl: SessionTtl) -> (SpawnedSessionHandle, Dial) {
    let (mut session, handle) = Session::<FramedBgpTransport>::new(config(peer, ttl));
    session.connect_factory = Some(Box::new(FramedBgpTransport::from_stream));
    let (dials_tx, mut dials) = mpsc::unbounded_channel();
    session.test_dials = Some(dials_tx);
    tokio::spawn(session.run());
    handle.start().await;
    let dial = tokio::time::timeout(STEP, dials.recv())
        .await
        .expect("the session never dialled")
        .unwrap();
    (handle, dial)
}

/// A loopback connection from a client that sends with `client_ttl` (`None`:
/// the OS default). Returns the accepted end, for the session, and the
/// client's end.
async fn connection(ip: IpAddr, client_ttl: Option<u8>) -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let client = match ip {
        IpAddr::V4(_) => TcpSocket::new_v4(),
        IpAddr::V6(_) => TcpSocket::new_v6(),
    }
    .unwrap();
    if let Some(t) = client_ttl {
        ttl::apply(
            &client,
            ttl::family_of(ip),
            SessionTtl::Hops(NonZeroU8::new(t).unwrap()),
        )
        .unwrap();
    }
    let (client, accepted) = tokio::join!(
        client.connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    (accepted.unwrap().0, client.unwrap())
}

async fn recv(peer: &mut FramedBgpTransport, within: Duration) -> Option<Option<BgpMessage>> {
    tokio::time::timeout(within, peer.recv())
        .await
        .ok()
        .map(|m| m.map(|m| m.expect("decode error")))
}

/// Linux's count of segments dropped for a TTL below the socket's minimum
/// (`TCPMinTTLDrop` in `/proc/net/netstat`; IPv4 and IPv6 share it). `None`
/// where the kernel does not report it.
fn min_ttl_drops() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/net/netstat").ok()?;
    let mut lines = text.lines().filter(|l| l.starts_with("TcpExt:"));
    let names = lines.next()?.split_whitespace();
    let values = lines.next()?.split_whitespace();
    names
        .zip(values)
        .find(|(n, _)| *n == "TCPMinTTLDrop")
        .and_then(|(_, v)| v.parse().ok())
}

/// A listening peer that answers at TTL 255, as a GTSM peer must (RFC 5082
/// §3), and, with `min`, drops what arrives below it. A GTSM dial needs the
/// first: its socket drops a SYN-ACK sent at the OS default.
fn gtsm_peer_listener(ip: IpAddr, min: Option<u8>) -> TcpListener {
    let family = ttl::family_of(ip);
    let l = std::net::TcpListener::bind(SocketAddr::new(ip, 0)).unwrap();
    ttl::apply(&l, family, SessionTtl::Hops(NonZeroU8::MAX)).unwrap();
    if let Some(min) = min {
        pathvector_sys::min_ttl::set_min_ttl(std::os::fd::AsFd::as_fd(&l), family, min).unwrap();
    }
    l.set_nonblocking(true).unwrap();
    TcpListener::from_std(l).unwrap()
}

// ── readback: the setting is on the socket ──────────────────────────────────

/// The outbound socket carries the TTL before `connect()`: `tcp_connect`
/// (what `start_dial` runs) returns a socket holding it, for each setting
/// and both families.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_dialled_socket_holds_the_session_ttl() {
    for ip in families() {
        let family = ttl::family_of(ip);
        let listener = gtsm_peer_listener(ip, None);
        let addr = listener.local_addr().unwrap();
        for (setting, want) in [
            (SessionTtl::SINGLE_HOP, (1, 0)),
            (SessionTtl::Hops(two()), (2, 0)),
            (gtsm(1), (255, 255)),
            (gtsm(2), (255, 254)),
        ] {
            let stream = tcp_connect(&KernelTcpMd5, addr, None, setting)
                .await
                .unwrap();
            assert_eq!(
                ttl::read_back(&stream, family).unwrap(),
                want,
                "{ip}: {setting}"
            );
        }
    }
}

/// An inbound connection carries the session's TTL by the time the session
/// has sent its OPEN on it: the setting is applied before the connection is
/// used. Read back through a duplicate descriptor of the session's own
/// socket.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_accepted_connection_holds_the_session_ttl_before_its_open() {
    for ip in families() {
        let family = ttl::family_of(ip);
        for (setting, want) in [
            (SessionTtl::SINGLE_HOP, (1, 0)),
            (SessionTtl::Hops(two()), (2, 0)),
            (gtsm(1), (255, 255)),
            (gtsm(3), (255, 253)),
        ] {
            let (handle, _dial) = passive_session(ip, setting).await;
            let (accepted, client) = connection(ip, None).await;
            let session_socket = socket2::SockRef::from(&accepted).try_clone().unwrap();
            handle
                .incoming_sender()
                .send(SessionCommand::IncomingConnection(accepted))
                .await
                .unwrap();
            let mut client = FramedBgpTransport::from_stream(client);
            assert!(
                matches!(
                    recv(&mut client, STEP).await,
                    Some(Some(BgpMessage::Open(_)))
                ),
                "{ip}: the session adopts the connection and sends its OPEN"
            );
            assert_eq!(
                ttl::read_back(&session_socket, family).unwrap(),
                want,
                "{ip}: {setting}"
            );
        }
    }
}

/// Through the daemon's own listener, which sends at TTL 255 and whose
/// accepted sockets inherit 255: a session with the OS default (the daemon's
/// iBGP setting) puts the inherited 255 back to the system default before
/// its OPEN, so a passive iBGP session sends exactly what an active one
/// does. The expected value is read from a fresh, untouched socket, not
/// assumed. The precondition, read on a duplicate of the accepted socket
/// before the session has it, shows the listener's 255 really was inherited;
/// without it the check below would pass on its own.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_accepted_connection_with_the_os_default_drops_the_listeners_ttl() {
    use std::sync::Arc;

    use super::listener::{BgpListener, ListenerKeys};

    for ip in families() {
        let family = ttl::family_of(ip);
        let fresh = match ip {
            IpAddr::V4(_) => TcpSocket::new_v4(),
            IpAddr::V6(_) => TcpSocket::new_v6(),
        }
        .unwrap();
        let os_default = ttl::read_back(&fresh, family).unwrap().0;
        assert_ne!(os_default, 255, "the check needs a default other than 255");

        let mut listener = BgpListener::bind(
            SocketAddr::new(ip, 0),
            Arc::new(ListenerKeys::new(KernelTcpMd5)),
        )
        .unwrap();
        let (handle, _dial) = passive_session(ip, SessionTtl::OsDefault).await;
        let (client, inbound) = tokio::join!(
            TcpStream::connect(listener.local_addr()),
            tokio::time::timeout(STEP, listener.accept())
        );
        let accepted = inbound.unwrap().unwrap().into_stream();
        let session_socket = socket2::SockRef::from(&accepted).try_clone().unwrap();
        assert_eq!(
            ttl::read_back(&session_socket, family).unwrap(),
            (255, 0),
            "{ip}: precondition, the accepted socket inherits the listener's TTL"
        );
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(accepted))
            .await
            .unwrap();
        let mut client = FramedBgpTransport::from_stream(client.unwrap());
        assert!(
            matches!(
                recv(&mut client, STEP).await,
                Some(Some(BgpMessage::Open(_)))
            ),
            "{ip}: the session adopts the connection and sends its OPEN"
        );
        assert_eq!(
            ttl::read_back(&session_socket, family).unwrap(),
            (os_default, 0),
            "{ip}: the session sends with the OS default, not the listener's 255"
        );
    }
}

// ── failure: a connection whose TTL cannot be set is not used ───────────────

/// The session's reaction when the kernel refuses the setting: the accepted
/// connection is closed without a byte of BGP, and the session stays
/// available for a connection that can be set. The kernel is made to refuse
/// for real: a session for an IPv6 peer sets the IPv6 options, and an IPv4
/// socket answers `IPV6_UNICAST_HOPS` with `ENOPROTOOPT`. (The listener never
/// hands a session a connection of the other family; this only drives the
/// error path.) The control hands the same session an IPv6 connection, which
/// it adopts.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_connection_the_ttl_cannot_be_set_on_is_closed_unused() {
    if !families().contains(&V6) {
        return;
    }
    let (handle, _dial) = passive_session(V6, gtsm(1)).await;

    let (wrong_family, client) = connection(V4, None).await;
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(wrong_family))
        .await
        .unwrap();
    let mut client = FramedBgpTransport::from_stream(client);
    assert_eq!(
        recv(&mut client, STEP).await,
        Some(None),
        "closed without anything sent on it"
    );

    let (right_family, client) = connection(V6, Some(255)).await;
    handle
        .incoming_sender()
        .send(SessionCommand::IncomingConnection(right_family))
        .await
        .unwrap();
    let mut client = FramedBgpTransport::from_stream(client);
    assert!(
        matches!(
            recv(&mut client, STEP).await,
            Some(Some(BgpMessage::Open(_)))
        ),
        "control: the session still adopts a connection it can set"
    );
}

// ── on the wire: GTSM is enforced ───────────────────────────────────────────

/// Passive side, RFC 5082 §3. The session (GTSM, one hop) adopts a
/// connection whose client sends at TTL 254: the session's OPEN reaches the
/// client, the client's OPEN is dropped by the kernel, so no KEEPALIVE comes
/// back. When the client then sends at 255, the kernel's retransmission of
/// that same OPEN gets through and the session answers it: the OPEN was held
/// up by its TTL, nothing else. The control client at 255 gets its KEEPALIVE
/// at once.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_gtsm_session_drops_what_arrives_below_its_minimum() {
    for ip in families() {
        let family = ttl::family_of(ip);

        // Control: in range.
        let (handle, _dial) = passive_session(ip, gtsm(1)).await;
        let (accepted, client) = connection(ip, Some(255)).await;
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(accepted))
            .await
            .unwrap();
        let mut client = FramedBgpTransport::from_stream(client);
        assert!(matches!(
            recv(&mut client, STEP).await,
            Some(Some(BgpMessage::Open(_)))
        ));
        client.send(peer_open()).await.unwrap();
        assert_eq!(
            recv(&mut client, STEP).await,
            Some(Some(BgpMessage::Keepalive)),
            "{ip}: control: an OPEN at TTL 255 is answered"
        );
        drop(handle);

        // One hop too far.
        let drops_before = min_ttl_drops();
        let (handle, _dial) = passive_session(ip, gtsm(1)).await;
        let (accepted, client) = connection(ip, Some(254)).await;
        let client_socket = socket2::SockRef::from(&client).try_clone().unwrap();
        handle
            .incoming_sender()
            .send(SessionCommand::IncomingConnection(accepted))
            .await
            .unwrap();
        let mut client = FramedBgpTransport::from_stream(client);
        assert!(
            matches!(
                recv(&mut client, STEP).await,
                Some(Some(BgpMessage::Open(_)))
            ),
            "{ip}: the session's own OPEN, sent at 255, reaches the client"
        );
        client.send(peer_open()).await.unwrap();
        assert_eq!(
            recv(&mut client, QUIET).await,
            None,
            "{ip}: RFC 5082 §3: an OPEN at TTL 254 to a one-hop GTSM session is dropped"
        );
        if let (Some(before), Some(after)) = (drops_before, min_ttl_drops()) {
            assert!(
                after > before,
                "{ip}: the kernel counted no TTL drop ({before} → {after})"
            );
        }

        // The same bytes, retransmitted at 255, are accepted.
        ttl::apply(
            &client_socket,
            family,
            SessionTtl::Hops(NonZeroU8::new(255).unwrap()),
        )
        .unwrap();
        assert_eq!(
            recv(&mut client, Duration::from_secs(10)).await,
            Some(Some(BgpMessage::Keepalive)),
            "{ip}: the retransmitted OPEN at TTL 255 is answered"
        );
    }
}

/// Active side. A listener that requires TTL 255 (a GTSM peer) never sees a
/// SYN sent at TTL 1, and accepts one from a GTSM session. The SYN carries
/// the TTL, so it was on the socket before `connect()`.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_gtsm_peer_accepts_only_the_gtsm_dial() {
    for ip in families() {
        let listener = gtsm_peer_listener(ip, Some(255));
        let addr = listener.local_addr().unwrap();

        let single_hop = tokio::time::timeout(
            QUIET,
            tcp_connect(&KernelTcpMd5, addr, None, SessionTtl::SINGLE_HOP),
        )
        .await;
        assert!(
            single_hop.is_err(),
            "{ip}: a SYN at TTL 1 must not reach a listener requiring 255, got {single_hop:?}"
        );

        let stream = tokio::time::timeout(STEP, tcp_connect(&KernelTcpMd5, addr, None, gtsm(1)))
            .await
            .expect("the GTSM dial completes")
            .unwrap();
        let (accepted, from) = tokio::time::timeout(STEP, listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(from, stream.local_addr().unwrap(), "{ip}");
        drop(accepted);
    }
}
