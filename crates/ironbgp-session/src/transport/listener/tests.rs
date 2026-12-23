//! Unit tests for [`ListenerKeys`] and [`BgpListener`] with a fake
//! [`TcpMd5Port`].
//!
//! The fake never puts a key in the kernel, so these tests prove the
//! listener's own logic (what it installs, when, and what it admits) on every
//! platform. That the kernel then enforces an installed key is proven
//! against a live kernel in `tests/listener_md5_loopback.rs`.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::BorrowedFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

use super::*;
use crate::transport::tcp_md5::{TcpMd5Key, TcpMd5Unsupported};

const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const OTHER_V4: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
const PEER_V6: IpAddr = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1));

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    /// An install: the peer, the key, and (when the fake probes for it)
    /// whether the socket was already listening at the time.
    Install {
        peer: IpAddr,
        key: TcpMd5Key,
        listening: Option<bool>,
    },
    Remove(IpAddr),
}

#[derive(Clone, Copy)]
enum Outcome {
    Ok,
    Unsupported,
    NoMemory,
}

impl Outcome {
    fn result(self) -> Result<(), TcpMd5Error> {
        match self {
            Self::Ok => Ok(()),
            Self::Unsupported => Err(TcpMd5Error::Unsupported(TcpMd5Unsupported::Platform)),
            Self::NoMemory => Err(TcpMd5Error::Os(io::Error::from_raw_os_error(libc_enomem()))),
        }
    }
}

/// `ENOMEM`, the same on Linux and macOS.
const fn libc_enomem() -> i32 {
    12
}

/// A [`TcpMd5Port`] whose install result is scripted and which records
/// every call.
struct FakePort {
    install: Mutex<Outcome>,
    calls: Mutex<Vec<Call>>,
    /// Probe whether the socket is listening at each install. Only for
    /// tests with nothing queued, since the probe would take a connection.
    probe_listening: bool,
}

impl FakePort {
    fn new(install: Outcome) -> Self {
        Self {
            install: Mutex::new(install),
            calls: Mutex::new(Vec::new()),
            probe_listening: false,
        }
    }
}

/// Whether `socket` is listening: `accept()` on a non-listening socket fails
/// with `EINVAL`; on a listening non-blocking one with nothing queued it
/// would block.
fn is_listening(socket: BorrowedFd<'_>) -> bool {
    match socket2::SockRef::from(&socket).accept() {
        Ok(_) => panic!("probe_listening used with a connection queued"),
        Err(e) => e.kind() == io::ErrorKind::WouldBlock,
    }
}

impl TcpMd5Port for FakePort {
    fn install(
        &self,
        socket: BorrowedFd<'_>,
        peer: IpAddr,
        key: &TcpMd5Key,
    ) -> Result<(), TcpMd5Error> {
        self.calls.lock().unwrap().push(Call::Install {
            peer,
            key: key.clone(),
            listening: self.probe_listening.then(|| is_listening(socket)),
        });
        self.install.lock().unwrap().result()
    }

    fn remove(&self, _socket: BorrowedFd<'_>, peer: IpAddr) -> Result<(), TcpMd5Error> {
        self.calls.lock().unwrap().push(Call::Remove(peer));
        Ok(())
    }
}

fn key(s: &str) -> TcpMd5Key {
    s.parse().unwrap()
}

fn required(k: &str) -> TcpMd5Auth {
    TcpMd5Auth::required(key(k))
}

fn best_effort(k: &str) -> TcpMd5Auth {
    TcpMd5Auth::new(key(k), Md5Enforcement::BestEffort)
}

fn keys(outcome: Outcome) -> Arc<ListenerKeys<FakePort>> {
    Arc::new(ListenerKeys::new(FakePort::new(outcome)))
}

/// Keys whose fake records whether each install happened before `listen()`.
fn probing_keys() -> Arc<ListenerKeys<FakePort>> {
    let mut port = FakePort::new(Outcome::Ok);
    port.probe_listening = true;
    Arc::new(ListenerKeys::new(port))
}

/// Connects to `addr` and waits until the server side of the handshake has
/// completed, so the connection is in the accept queue. `connect()` returns
/// on the SYN-ACK, which can be before the server has processed the final
/// ACK.
async fn queued_connection(addr: SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    s
}

fn calls(keys: &ListenerKeys<FakePort>) -> Vec<Call> {
    keys.port.calls.lock().unwrap().clone()
}

fn bind(keys: &Arc<ListenerKeys<FakePort>>) -> BgpListener<FakePort> {
    BgpListener::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(keys)).unwrap()
}

/// The next admitted connection, or `None` within a short wait.
async fn try_accept(l: &mut BgpListener<FakePort>) -> Option<Inbound> {
    tokio::time::timeout(Duration::from_millis(200), l.accept())
        .await
        .ok()
        .map(|r| r.expect("accept"))
}

/// `true` if the server closed `client` without sending anything.
async fn closed_by_server(mut client: TcpStream) -> bool {
    let mut buf = [0u8; 1];
    match tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf)).await {
        Ok(Ok(0)) => true,
        Ok(Err(e)) => e.kind() == io::ErrorKind::ConnectionReset,
        Ok(Ok(_)) | Err(_) => false,
    }
}

// ── keys present at bind time ────────────────────────────────────────────────

/// Keys configured before the listener exists wait for it, and are
/// installed when it binds, before `listen()`, so no handshake can complete
/// without them (RFC 5925 §8: validated "on all incoming segments").
#[tokio::test]
async fn key_configured_before_bind_is_installed_before_listen() {
    let keys = probing_keys();
    assert_eq!(
        keys.set_peer(LOOPBACK, required("k")),
        Ok(ListenerProtection::Deferred)
    );
    assert_eq!(
        keys.admission(LOOPBACK),
        Admission::Rejected(Rejection::NoListener)
    );

    let _l = bind(&keys);

    assert_eq!(
        calls(&keys),
        vec![Call::Install {
            peer: LOOPBACK,
            key: key("k"),
            listening: Some(false)
        }]
    );
    assert_eq!(keys.admission(LOOPBACK), Admission::Authenticated);
}

/// An IPv4 listener installs only IPv4 keys. An IPv6 peer's key needs the
/// IPv6 listener: Linux rejects an `AF_INET6` key on an `AF_INET` socket
/// (`tcp_v4_parse_md5_keys`: `if (sin->sin_family != AF_INET) return
/// -EINVAL`).
#[tokio::test]
async fn listener_installs_only_its_own_family() {
    let keys = keys(Outcome::Ok);
    let _ = keys.set_peer(PEER_V6, required("v6"));
    let _ = keys.set_peer(OTHER_V4, required("v4"));

    let _l = bind(&keys);

    assert_eq!(
        calls(&keys),
        vec![Call::Install {
            peer: OTHER_V4,
            key: key("v4"),
            listening: None
        }]
    );
    assert_eq!(
        keys.admission(PEER_V6),
        Admission::Rejected(Rejection::NoListener)
    );
}

#[tokio::test]
async fn unknown_peer_is_unkeyed_and_admitted() {
    let keys = keys(Outcome::Ok);
    let _ = keys.set_peer(OTHER_V4, required("k"));
    let mut l = bind(&keys);
    let addr = l.local_addr();

    assert_eq!(keys.admission(LOOPBACK), Admission::Unkeyed);
    let client = TcpStream::connect(addr).await.unwrap();
    let inbound = try_accept(&mut l).await.expect("unkeyed peer admitted");
    assert_eq!(inbound.peer(), client.local_addr().unwrap());
}

#[tokio::test]
async fn second_listener_for_the_same_family_is_refused() {
    let keys = keys(Outcome::Ok);
    let _l = bind(&keys);
    let err = BgpListener::bind("127.0.0.1:0".parse().unwrap(), Arc::clone(&keys)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
}

/// Dropping the listener forgets its socket; binding again reinstalls the
/// keys on the new socket before it listens.
#[tokio::test]
async fn rebinding_reinstalls_keys() {
    let keys = probing_keys();
    let _ = keys.set_peer(LOOPBACK, required("k"));
    drop(bind(&keys));
    assert_eq!(
        keys.admission(LOOPBACK),
        Admission::Rejected(Rejection::NoListener)
    );

    let _l = bind(&keys);
    let installs = calls(&keys);
    assert_eq!(installs.len(), 2);
    assert!(matches!(
        installs[1],
        Call::Install {
            listening: Some(false),
            ..
        }
    ));
    assert_eq!(keys.admission(LOOPBACK), Admission::Authenticated);
}

// ── keys that cannot be installed ───────────────────────────────────────────

/// Issue #66 / RFC 5925 §8: a required key that this host cannot enforce
/// must not leave the listener open to the peer. The kernel does not drop
/// the unsigned handshake, so the listener must close the connection itself.
#[tokio::test]
async fn required_key_that_cannot_be_enforced_rejects_the_peer() {
    let keys = keys(Outcome::Unsupported);
    let _ = keys.set_peer(LOOPBACK, required("k"));
    let mut l = bind(&keys);
    let addr = l.local_addr();

    let refusal = KeyRefusal::NotEnforceable(TcpMd5Unsupported::Platform);
    assert_eq!(
        keys.admission(LOOPBACK),
        Admission::Rejected(Rejection::KeyNotInstalled(refusal))
    );

    let client = TcpStream::connect(addr).await.unwrap();
    assert!(try_accept(&mut l).await.is_none(), "must not be returned");
    assert!(closed_by_server(client).await, "must be closed");
}

/// Same, for a key added after the listener is bound: `set_peer` reports the
/// refusal to its caller.
#[tokio::test]
async fn set_peer_reports_a_required_key_it_cannot_enforce() {
    let keys = keys(Outcome::Unsupported);
    let mut l = bind(&keys);
    let addr = l.local_addr();

    let err = keys.set_peer(LOOPBACK, required("k")).unwrap_err();
    assert_eq!(err.peer(), LOOPBACK);
    assert_eq!(
        err.refusal(),
        KeyRefusal::NotEnforceable(TcpMd5Unsupported::Platform)
    );

    let client = TcpStream::connect(addr).await.unwrap();
    assert!(try_accept(&mut l).await.is_none());
    assert!(closed_by_server(client).await);
}

/// The `BestEffort` opt-in accepts the peer unauthenticated, and says so.
#[tokio::test]
async fn best_effort_key_that_cannot_be_enforced_admits_unauthenticated() {
    let keys = keys(Outcome::Unsupported);
    let mut l = bind(&keys);
    let addr = l.local_addr();

    assert_eq!(
        keys.set_peer(LOOPBACK, best_effort("k")),
        Ok(ListenerProtection::Unenforced(TcpMd5Unsupported::Platform))
    );
    assert_eq!(
        keys.admission(LOOPBACK),
        Admission::Unauthenticated(TcpMd5Unsupported::Platform)
    );
    let _client = TcpStream::connect(addr).await.unwrap();
    assert!(try_accept(&mut l).await.is_some());
}

/// `BestEffort` covers only "this host cannot do TCP MD5". Any other
/// failure to install the key rejects the peer.
#[tokio::test]
async fn os_error_rejects_even_a_best_effort_peer() {
    let keys = keys(Outcome::NoMemory);
    let _l = bind(&keys);

    let err = keys.set_peer(LOOPBACK, best_effort("k")).unwrap_err();
    assert_eq!(
        err.refusal(),
        KeyRefusal::Os {
            kind: io::Error::from_raw_os_error(libc_enomem()).kind(),
            errno: Some(libc_enomem())
        }
    );
    assert!(matches!(
        keys.admission(LOOPBACK),
        Admission::Rejected(Rejection::KeyNotInstalled(KeyRefusal::Os { .. }))
    ));
}

/// A refused key elsewhere does not affect other peers.
#[tokio::test]
async fn refused_key_does_not_affect_other_peers() {
    let keys = keys(Outcome::Unsupported);
    let _ = keys.set_peer(OTHER_V4, required("k"));
    let mut l = bind(&keys);
    let addr = l.local_addr();

    let _client = TcpStream::connect(addr).await.unwrap();
    assert!(try_accept(&mut l).await.is_some());
}

// ── keys changed while listening ─────────────────────────────────────────────

/// Unsettled keys per family, checked against a full scan of the table.
fn unsettled(keys: &ListenerKeys<FakePort>, family: AddressFamily) -> usize {
    let inner = keys.lock();
    let scanned = inner
        .peers
        .iter()
        .filter(|(ip, e)| AddressFamily::of(**ip) == family && e.state.is_unsettled())
        .count();
    assert_eq!(
        inner.unsettled[family.index()],
        scanned,
        "count out of sync"
    );
    scanned
}

/// The race this module closes. Linux copies the listener's key into a
/// connection when its handshake completes (`tcp_v4_syn_recv_sock`, "Copy
/// over the MD5 key from the original socket"), so a connection that
/// completed before the key was installed carries no key, even if it is
/// accepted afterwards. It must be rejected; a connection made after the
/// socket was replaced is admitted.
#[tokio::test]
async fn connection_queued_before_a_new_key_is_rejected() {
    let keys = keys(Outcome::Ok);
    let mut l = bind(&keys);
    let addr = l.local_addr();

    // Handshake completes with no key; the connection waits in the queue.
    let early = queued_connection(addr).await;

    assert_eq!(
        keys.set_peer(LOOPBACK, required("k")),
        Ok(ListenerProtection::Enforced)
    );
    assert_eq!(
        calls(&keys),
        vec![Call::Install {
            peer: LOOPBACK,
            key: key("k"),
            listening: None
        }]
    );
    assert_eq!(
        keys.admission(LOOPBACK),
        Admission::Rejected(Rejection::KeyChangePending)
    );

    assert!(
        try_accept(&mut l).await.is_none(),
        "the pre-key connection must not be returned"
    );
    assert!(closed_by_server(early).await, "and must be closed");
    assert_eq!(keys.admission(LOOPBACK), Admission::Authenticated);
    assert_eq!(l.local_addr(), addr, "replacement keeps the address");

    let late = TcpStream::connect(addr).await.unwrap();
    let inbound = try_accept(&mut l).await.expect("post-key connection");
    assert_eq!(inbound.peer(), late.local_addr().unwrap());
}

/// A key installed while listening makes the listener replace its socket:
/// the new socket at the same address gets every key before `listen()`, so
/// no connection it produces can predate the key. Waiting cannot prove that
/// about the old socket (a connection whose key was copied before the
/// change can be appended to the queue after any check), so the old socket
/// is shut down instead (`inet_shutdown` → `tcp_disconnect` →
/// `inet_csk_listen_stop`).
#[tokio::test]
async fn key_change_replaces_the_socket_with_keys_installed_before_listen() {
    let keys = probing_keys();
    let mut l = bind(&keys);
    let addr = l.local_addr();

    let _ = keys.set_peer(LOOPBACK, required("k"));
    assert!(try_accept(&mut l).await.is_none());

    assert_eq!(
        calls(&keys),
        vec![
            Call::Install {
                peer: LOOPBACK,
                key: key("k"),
                listening: Some(true)
            },
            Call::Install {
                peer: LOOPBACK,
                key: key("k"),
                listening: Some(false)
            },
        ],
        "installed on the live socket, then on the replacement before listen()"
    );
    assert_eq!(keys.admission(LOOPBACK), Admission::Authenticated);
    assert_eq!(unsettled(&keys, AddressFamily::V4), 0);

    let client = TcpStream::connect(addr).await.unwrap();
    let inbound = try_accept(&mut l).await.expect("replacement listens");
    assert_eq!(inbound.peer(), client.local_addr().unwrap());
}

/// Rotation: the new key replaces the old one on the socket, connections
/// queued under the old key are discarded, and the socket is replaced.
#[tokio::test]
async fn rotation_installs_the_new_key_and_replaces_the_socket() {
    let keys = keys(Outcome::Ok);
    let _ = keys.set_peer(LOOPBACK, required("old"));
    let mut l = bind(&keys);
    let addr = l.local_addr();
    let queued = queued_connection(addr).await;

    assert_eq!(
        keys.set_peer(LOOPBACK, required("new")),
        Ok(ListenerProtection::Enforced)
    );
    assert_eq!(keys.configured(LOOPBACK), Some(required("new")));
    assert_eq!(
        calls(&keys).last(),
        Some(&Call::Install {
            peer: LOOPBACK,
            key: key("new"),
            listening: None
        })
    );
    assert!(try_accept(&mut l).await.is_none());
    assert!(closed_by_server(queued).await);
    assert_eq!(
        calls(&keys).len(),
        3,
        "old, new live, new on the replacement"
    );
    assert_eq!(keys.admission(LOOPBACK), Admission::Authenticated);
}

/// Setting the key a peer already has touches nothing and keeps admitting.
#[tokio::test]
async fn setting_the_same_key_again_is_a_no_op() {
    let keys = keys(Outcome::Ok);
    let _ = keys.set_peer(LOOPBACK, required("k"));
    let _l = bind(&keys);

    assert_eq!(
        keys.set_peer(LOOPBACK, required("k")),
        Ok(ListenerProtection::Enforced)
    );
    assert_eq!(calls(&keys).len(), 1);
    assert_eq!(keys.admission(LOOPBACK), Admission::Authenticated);
}

/// The per-family count behind the constant-time `has_unsettled` check
/// stays equal to a scan of the table through every transition: install
/// while listening, removal, a failed rotation, and socket replacement.
#[tokio::test]
async fn unsettled_count_follows_every_transition() {
    let keys = keys(Outcome::Ok);
    let mut l = bind(&keys);
    let _ = keys.set_peer(PEER_V6, required("v6")); // deferred: no IPv6 socket

    let _ = keys.set_peer(LOOPBACK, required("a"));
    let _ = keys.set_peer(OTHER_V4, required("b"));
    assert_eq!(unsettled(&keys, AddressFamily::V4), 2);
    assert!(keys.has_unsettled(AddressFamily::V4));
    assert!(!keys.has_unsettled(AddressFamily::V6));

    assert!(keys.remove_peer(LOOPBACK).unwrap());
    assert_eq!(unsettled(&keys, AddressFamily::V4), 1);

    *keys.port.install.lock().unwrap() = Outcome::NoMemory;
    assert!(keys.set_peer(OTHER_V4, required("b2")).is_err());
    assert_eq!(unsettled(&keys, AddressFamily::V4), 0);

    *keys.port.install.lock().unwrap() = Outcome::Ok;
    let _ = keys.set_peer(OTHER_V4, required("b3"));
    assert_eq!(unsettled(&keys, AddressFamily::V4), 1);
    assert!(try_accept(&mut l).await.is_none(), "replaces the socket");
    assert_eq!(unsettled(&keys, AddressFamily::V4), 0);
    assert_eq!(unsettled(&keys, AddressFamily::V6), 0);
}

// ── connections accepted around a key change ─────────────────────────────────

/// Codex review of PR #127: a connection taken off the old socket while
/// replacing it for peer A's key, from peer B that had no key yet, was
/// buffered and later returned even after B got a required key. It predates
/// B's key, so it must be discarded, also once B's key is fully in force.
#[tokio::test]
async fn buffered_connection_is_dropped_when_its_peer_gains_a_key() {
    let keys = keys(Outcome::Ok);
    let mut l = bind(&keys);
    let client = queued_connection(l.local_addr()).await;

    let _ = keys.set_peer(OTHER_V4, required("a"));
    l.replace_socket().unwrap();
    assert_eq!(
        l.ready.len(),
        1,
        "the unkeyed loopback connection is buffered"
    );

    let _ = keys.set_peer(LOOPBACK, required("b"));
    assert!(
        try_accept(&mut l).await.is_none(),
        "stale connection dropped"
    );
    assert_eq!(keys.admission(LOOPBACK), Admission::Authenticated);
    assert!(closed_by_server(client).await);
}

/// Same, when B's required key cannot be installed: B's connections are
/// refused, including the buffered one.
#[tokio::test]
async fn buffered_connection_is_dropped_when_its_peers_key_is_refused() {
    let keys = keys(Outcome::Ok);
    let mut l = bind(&keys);
    let client = queued_connection(l.local_addr()).await;

    let _ = keys.set_peer(OTHER_V4, required("a"));
    l.replace_socket().unwrap();
    assert_eq!(l.ready.len(), 1);

    *keys.port.install.lock().unwrap() = Outcome::Unsupported;
    assert!(keys.set_peer(LOOPBACK, required("b")).is_err());
    assert!(try_accept(&mut l).await.is_none());
    assert!(closed_by_server(client).await);
}

/// A connection handed over before its peer got a key stops being current,
/// so a caller that checks `is_current` after making the peer reachable
/// never uses a connection that predates the key.
#[tokio::test]
async fn accepted_connection_stops_being_current_when_its_peer_gains_a_key() {
    let keys = keys(Outcome::Ok);
    let mut l = bind(&keys);
    let _client = TcpStream::connect(l.local_addr()).await.unwrap();
    let inbound = try_accept(&mut l).await.expect("unkeyed peer admitted");
    assert!(l.is_current(&inbound));

    let _ = keys.set_peer(OTHER_V4, required("other"));
    assert!(l.is_current(&inbound), "another peer's key does not matter");

    let _ = keys.set_peer(LOOPBACK, required("k"));
    assert!(!l.is_current(&inbound));
    assert!(!keys.is_current(LOOPBACK, inbound.stamp()));
}

// ── removal ──────────────────────────────────────────────────────────────────

/// Removal takes the key off the socket with the separate remove operation
/// (an empty key would be a delete request to Linux, `tcp_v4_parse_md5_keys`:
/// `if (!cmd.tcpm_keylen) return tcp_md5_do_del(...)`), and the peer becomes
/// unkeyed.
#[tokio::test]
async fn removing_an_installed_key_takes_it_off_the_socket() {
    let keys = keys(Outcome::Ok);
    let _ = keys.set_peer(LOOPBACK, required("k"));
    let _l = bind(&keys);

    assert!(keys.remove_peer(LOOPBACK).unwrap());
    assert_eq!(calls(&keys).last(), Some(&Call::Remove(LOOPBACK)));
    assert_eq!(keys.admission(LOOPBACK), Admission::Unkeyed);
    assert_eq!(keys.configured(LOOPBACK), None);
    assert!(!keys.remove_peer(LOOPBACK).unwrap(), "already gone");
}

/// A key that never reached the socket is not removed from it (Linux would
/// answer `ENOENT`).
#[tokio::test]
async fn removing_a_key_that_was_never_installed_skips_the_socket() {
    let keys = keys(Outcome::Unsupported);
    let _ = keys.set_peer(LOOPBACK, required("k"));
    let _l = bind(&keys);

    assert!(keys.remove_peer(LOOPBACK).unwrap());
    assert!(!calls(&keys).contains(&Call::Remove(LOOPBACK)));
}

/// A failed rotation leaves the old key on the socket, so removal must
/// still take it off.
#[tokio::test]
async fn failed_rotation_still_removes_the_old_key() {
    let keys = keys(Outcome::Ok);
    let _ = keys.set_peer(LOOPBACK, required("old"));
    let _l = bind(&keys);
    *keys.port.install.lock().unwrap() = Outcome::NoMemory;

    assert!(keys.set_peer(LOOPBACK, required("new")).is_err());
    assert!(matches!(
        keys.admission(LOOPBACK),
        Admission::Rejected(Rejection::KeyNotInstalled(_))
    ));
    assert!(keys.remove_peer(LOOPBACK).unwrap());
    assert_eq!(calls(&keys).last(), Some(&Call::Remove(LOOPBACK)));
}

#[test]
fn debug_output_does_not_contain_keys() {
    let keys = ListenerKeys::new(FakePort::new(Outcome::Ok));
    let _ = keys.set_peer(LOOPBACK, required("hunter2"));
    assert!(!format!("{keys:?}").contains("hunter2"));
}

// ── error-path coverage ──────────────────────────────────────────────────────

/// Module documentation, "Key changes on a listening socket", step 1: on
/// replacing the socket the listener takes the queued connections off it,
/// "rejecting those from the changed peer and keeping the others". A peer
/// without a key whose connection was queued when another peer's key changed
/// is still served, on the same connection.
#[tokio::test]
async fn queued_connection_from_an_unchanged_peer_survives_a_replacement() {
    let keys = keys(Outcome::Ok);
    let mut l = bind(&keys);
    let mut client = queued_connection(l.local_addr()).await;

    // Installed while listening, so the socket must be replaced.
    assert_eq!(
        keys.set_peer(OTHER_V4, required("k")),
        Ok(ListenerProtection::Enforced)
    );

    let inbound = try_accept(&mut l)
        .await
        .expect("the unkeyed peer's queued connection must be kept");
    assert_eq!(inbound.peer(), client.local_addr().unwrap());
    assert!(l.is_current(&inbound));
    // It is the client's own connection, not a closed one.
    let mut server = inbound.into_stream();
    tokio::io::AsyncWriteExt::write_all(&mut server, b"x")
        .await
        .unwrap();
    let mut buf = [0u8; 1];
    client.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"x");
}

/// A best-effort key configured before the listener exists, on a host that
/// cannot enforce it, is accepted unauthenticated once the listener binds
/// (module documentation, "When the key cannot be enforced": "`BestEffort`:
/// the peer's connections are accepted unauthenticated"), and the bind does
/// not fail.
#[tokio::test]
async fn deferred_best_effort_key_that_cannot_be_enforced_admits_unauthenticated() {
    let keys = keys(Outcome::Unsupported);
    assert_eq!(
        keys.set_peer(LOOPBACK, best_effort("k")),
        Ok(ListenerProtection::Deferred)
    );
    let mut l = bind(&keys);

    assert_eq!(
        keys.admission(LOOPBACK),
        Admission::Unauthenticated(TcpMd5Unsupported::Platform)
    );
    let _client = TcpStream::connect(l.local_addr()).await.unwrap();
    assert!(try_accept(&mut l).await.is_some());
}

/// The messages an operator sees name the peer and the cause.
#[test]
fn refusals_say_which_peer_and_why() {
    let os = ListenerKeyError {
        peer: OTHER_V4,
        refusal: KeyRefusal::Os {
            kind: io::ErrorKind::OutOfMemory,
            errno: Some(libc_enomem()),
        },
    };
    let text = os.to_string();
    assert!(text.contains("192.0.2.1"), "{text}");
    assert!(
        text.contains(&io::Error::from_raw_os_error(libc_enomem()).to_string()),
        "{text}"
    );

    let kind_only = KeyRefusal::Os {
        kind: io::ErrorKind::PermissionDenied,
        errno: None,
    }
    .to_string();
    assert!(
        kind_only.contains(&io::Error::from(io::ErrorKind::PermissionDenied).to_string()),
        "{kind_only}"
    );

    let unenforceable = KeyRefusal::NotEnforceable(TcpMd5Unsupported::Platform).to_string();
    assert!(unenforceable.contains("required"), "{unenforceable}");

    for (rejection, needle) in [
        (Rejection::KeyChangePending, "changed"),
        (Rejection::NoListener, "no listening socket"),
        (
            Rejection::KeyNotInstalled(KeyRefusal::NotEnforceable(TcpMd5Unsupported::Platform)),
            "not installed",
        ),
    ] {
        let text = rejection.to_string();
        assert!(text.contains(needle), "{rejection:?}: {text}");
    }
}

// ── TTL of the listening socket (issue #338, ADR-065) ────────────────────────

/// The listening socket, and its replacement after a key change, sends at
/// TTL 255, the value RFC 5082 §3 requires of every packet of a GTSM session:
/// the SYN-ACK of a passive open leaves from it before any session can set
/// its own TTL. Read back from the kernel, both families.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_listening_socket_sends_at_ttl_255() {
    use crate::transport::ttl::{self, IpFamily};

    let read = |l: &BgpListener<FakePort>, family| {
        ttl::read_back(l.listener.as_ref().expect("bound"), family).unwrap()
    };
    let keys = keys(Outcome::Ok);
    let mut l = bind(&keys);
    assert_eq!(read(&l, IpFamily::V4), (255, 0));

    // A key installed while listening makes the listener replace its socket.
    let _ = keys.set_peer(LOOPBACK, required("k")).unwrap();
    l.replace_socket().unwrap();
    assert_eq!(read(&l, IpFamily::V4), (255, 0), "the replacement socket");

    let v6_keys = self::keys(Outcome::Ok);
    if let Ok(l6) = BgpListener::bind("[::1]:0".parse().unwrap(), v6_keys) {
        assert_eq!(read(&l6, IpFamily::V6), (255, 0));
    } else {
        eprintln!("no IPv6 loopback: IPv6 case skipped");
    }
}

/// On the wire: a GTSM peer (a client that drops anything below TTL 255)
/// completes its handshake with the listener, so the SYN-ACK arrived at 255.
/// Without the listener's TTL the SYN-ACK leaves at the OS default and the
/// client's connect times out.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_gtsm_peer_completes_its_handshake_with_the_listener() {
    use crate::transport::ttl::{self, IpFamily, SessionTtl};

    let keys = keys(Outcome::Ok);
    let mut l = bind(&keys);
    let client = tokio::net::TcpSocket::new_v4().unwrap();
    ttl::apply(
        &client,
        IpFamily::V4,
        SessionTtl::Gtsm(ttl::GtsmHops::new(1).unwrap()),
    )
    .unwrap();
    let connected = tokio::time::timeout(Duration::from_secs(5), client.connect(l.local_addr()))
        .await
        .expect("the SYN-ACK must reach a client requiring TTL 255")
        .unwrap();
    let inbound = tokio::time::timeout(Duration::from_secs(5), l.accept())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inbound.peer(), connected.local_addr().unwrap());
}

/// Draining the socket being replaced (`take_queued`): its queue is discarded
/// once the drain ends, so a transient accept error must not end it. accept(2)
/// reports `ECONNABORTED` for a queued connection that was reset and `EINTR`
/// for a signal; neither empties the queue. An empty queue (`EAGAIN`) ends the
/// drain, and a hard error ends it with a warning.
#[test]
fn a_transient_accept_error_does_not_end_the_drain_of_a_replaced_socket() {
    use io::ErrorKind::{ConnectionAborted, Interrupted, InvalidInput, Other, WouldBlock};
    assert_eq!(QueuedAccept::after_error(WouldBlock), QueuedAccept::Drained);
    for kind in [ConnectionAborted, Interrupted] {
        assert_eq!(
            QueuedAccept::after_error(kind),
            QueuedAccept::Retry,
            "{kind:?}"
        );
    }
    // EINVAL: the socket is not listening.
    for kind in [InvalidInput, Other] {
        assert_eq!(
            QueuedAccept::after_error(kind),
            QueuedAccept::Failed,
            "{kind:?}"
        );
    }
}

/// `MAX_QUEUED` is the most connections a queue can hold, so a drain of that
/// many empties it before the socket is replaced. Linux refuses a new
/// connection only once the queue holds *more* than the backlog
/// (`sk_acceptq_is_full`: `sk_ack_backlog > sk_max_ack_backlog`), so a full
/// queue holds the backlog plus one.
#[test]
fn a_drain_takes_as_many_connections_as_a_full_queue_holds() {
    assert_eq!(MAX_QUEUED, usize::try_from(LISTEN_BACKLOG).unwrap() + 1);
}

// ── what a flood of connections writes (issue #651) ──────────────────────────

/// What a listener did with a flood of connections.
#[derive(Debug, PartialEq, Eq)]
struct Flood {
    /// Connections handed over.
    accepted: u64,
    /// The counters, by name.
    counted: Vec<(String, u64)>,
    /// WARN lines about one connection each.
    in_full: u64,
    /// Connections the summaries tell of.
    summarised: u64,
}

/// Queues `n` connections and has the listener deal with them all, then
/// leaves it alone for two hours on a paused clock, so that its summary falls
/// due.
async fn flood(l: &mut BgpListener<FakePort>, n: usize) -> Flood {
    use crate::transport::tests::failed_connection_log::Lines;
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut lines = Lines::capture_paused();
    let addr = l.local_addr();
    let clients: Vec<_> = (0..n)
        .map(|_| std::net::TcpStream::connect(addr).unwrap())
        .collect();
    // As in `queued_connection`, for the last of them.
    std::thread::sleep(Duration::from_millis(50));
    let mut accepted = 0;
    while let Ok(inbound) = tokio::time::timeout(Duration::from_secs(7200), l.accept()).await {
        inbound.unwrap();
        accepted += 1;
    }
    drop(clients);

    let counted = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .map(|(key, _, _, value)| {
            let DebugValue::Counter(n) = value else {
                panic!("no counter")
            };
            let peer = key.key().labels().find(|l| l.key() == "peer").unwrap();
            assert_eq!(peer.value(), "127.0.0.1");
            (key.key().name().to_owned(), n)
        })
        .collect();
    let (mut in_full, mut summarised) = (0, 0);
    for line in lines.taken() {
        if line.level != tracing::Level::WARN {
            continue;
        }
        if line.message().starts_with("more inbound BGP connections") {
            assert_eq!(line.fields["peer"], "127.0.0.1");
            summarised += line.fields["count"].parse::<u64>().unwrap();
        } else {
            assert!(line.fields["peer"].starts_with("127.0.0.1:"), "{line:?}");
            in_full += 1;
        }
    }
    Flood {
        accepted,
        counted,
        in_full,
        summarised,
    }
}

const REFUSED: &str = "ironbgp_session_connections_refused_total";

/// A listener whose peer has a key that cannot be installed.
fn refusing() -> BgpListener<FakePort> {
    let keys = keys(Outcome::Unsupported);
    let l = bind(&keys);
    keys.set_peer(LOOPBACK, required("k")).unwrap_err();
    l
}

/// Every rejected connection is counted, and is in one line: the first five
/// in full, the rest in a summary that comes though the flood has stopped.
#[tokio::test(start_paused = true)]
async fn a_flood_of_rejected_connections_is_counted_and_its_lines_are_bounded() {
    let seen = flood(&mut refusing(), 100).await;
    let expected = Flood {
        accepted: 0,
        counted: vec![(REFUSED.to_owned(), 100)],
        in_full: 5,
        summarised: 95,
    };
    assert_eq!(seen, expected);
}

/// The same for connections accepted unauthenticated, all of which are still
/// handed over.
#[tokio::test(start_paused = true)]
async fn a_flood_of_unauthenticated_connections_is_counted_and_its_lines_are_bounded() {
    let keys = keys(Outcome::Unsupported);
    let mut l = bind(&keys);
    let _ = keys.set_peer(LOOPBACK, best_effort("k")).unwrap();
    let seen = flood(&mut l, 100).await;
    let expected = Flood {
        accepted: 100,
        counted: vec![(
            "ironbgp_session_unauthenticated_connections_total".to_owned(),
            100,
        )],
        in_full: 5,
        summarised: 95,
    };
    assert_eq!(seen, expected);
}

/// A host that is no configured peer writes no WARN line and adds no series,
/// however often it connects: the caller is handed the connection and closes
/// it.
#[tokio::test(start_paused = true)]
async fn a_host_that_is_no_peer_is_neither_counted_nor_warned_about() {
    let seen = flood(&mut bind(&keys(Outcome::Ok)), 100).await;
    let expected = Flood {
        accepted: 100,
        counted: vec![],
        in_full: 0,
        summarised: 0,
    };
    assert_eq!(seen, expected);
}

/// The checks above fail without what they check.
#[tokio::test(start_paused = true)]
async fn flood_negative_controls_fail_their_checks() {
    use crate::mutants::{Mutant, activate};

    {
        let _mutant = activate(Mutant::LinesUnbounded);
        assert_eq!(flood(&mut refusing(), 20).await.in_full, 20);
    }
    let _mutant = activate(Mutant::RefusalUncounted);
    assert_eq!(flood(&mut refusing(), 20).await.counted, vec![]);
}

// ── a replacement that cannot be bound (issue #312) ──────────────────────────

/// A listener, and a socket beside it that keeps its address from being bound
/// again. Linux lets the two share an address while both have `SO_REUSEADDR`
/// and only one listens (`inet_csk_bind_conflict`); once this one no longer
/// has the option, it conflicts with any later bind.
#[cfg(target_os = "linux")]
fn bind_blocked(keys: &Arc<ListenerKeys<FakePort>>) -> (BgpListener<FakePort>, Socket) {
    let blocker = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    blocker.set_reuse_address(true).unwrap();
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    blocker.bind(&any.into()).unwrap();
    let addr = blocker.local_addr().unwrap().as_socket().unwrap();
    let listener = BgpListener::bind(addr, Arc::clone(keys)).unwrap();
    blocker.set_reuse_address(false).unwrap();
    (listener, blocker)
}

/// What the listener's observer has been told.
#[cfg(target_os = "linux")]
fn observed(l: &mut BgpListener<FakePort>) -> impl Fn() -> Vec<Result<(), io::ErrorKind>> + use<> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let writer = Arc::clone(&seen);
    l.on_replacement(move |outcome| {
        writer
            .lock()
            .unwrap()
            .push(outcome.map_err(io::Error::kind));
    });
    move || seen.lock().unwrap().clone()
}

/// Every failed attempt is reported, and the success as soon as it happens,
/// not when somebody next connects.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn each_failed_replacement_and_the_recovery_are_reported() {
    const IN_USE: Result<(), io::ErrorKind> = Err(io::ErrorKind::AddrInUse);
    let keys = keys(Outcome::Ok);
    let (mut l, blocker) = bind_blocked(&keys);
    let seen = observed(&mut l);
    assert!(l.is_listening());

    let _ = keys.set_peer(OTHER_V4, required("k")).unwrap();
    for attempts in 1..=2 {
        let error = l.accept().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert!(!l.is_listening());
        assert_eq!(seen(), vec![IN_USE; attempts]);
    }

    drop(blocker);
    // One poll: it binds, then waits for a connection.
    let accepted = tokio::time::timeout(Duration::ZERO, l.accept()).await;
    assert!(accepted.is_err(), "nobody connected");
    assert!(l.is_listening());
    assert_eq!(seen(), [IN_USE, IN_USE, Ok(())]);
    assert_eq!(keys.admission(OTHER_V4), Admission::Authenticated);
}

/// A connection taken off the old socket is handed over although the new one
/// could not be bound, so `accept` succeeds: the failure is reported anyway.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_failed_replacement_is_reported_though_accept_succeeds() {
    let keys = keys(Outcome::Ok);
    let (mut l, _blocker) = bind_blocked(&keys);
    let seen = observed(&mut l);
    let client = queued_connection(l.local_addr()).await;
    let _ = keys.set_peer(OTHER_V4, required("k")).unwrap();

    let inbound = l.accept().await.expect("the queued connection");
    assert_eq!(inbound.peer(), client.local_addr().unwrap());
    assert_eq!(seen(), [Err(io::ErrorKind::AddrInUse)]);
    assert!(!l.is_listening());
}
