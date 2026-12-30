//! Live-kernel check for issue #188: a TCP MD5 key for a link-local peer is
//! enforced on every link.
//!
//! A key is installed for an address without a scope, and two links can each
//! have a host with the same link-local address (RFC 4291 §2.5.6: "designed to
//! be used for addressing on a single link"). `net/ipv6/tcp_ipv6.c`,
//! `tcp_v6_parse_md5_keys`, reads no `sin6_scope_id`, and binds a key to a
//! device only through `TCP_MD5SIG_EXT` and only if it is a VRF. So the key
//! must cover the address wherever a segment arrives, and never leave one link
//! open.
//!
//! It creates interfaces, so it is `#[ignore]`d and needs `CAP_NET_ADMIN` in a
//! **disposable network namespace**:
//!
//! ```text
//! cargo test -p ironbgp-sys --test tcp_md5_link_local_netns --no-run
//! sudo unshare --net -- <test binary> --ignored
//! ```

#![cfg(target_os = "linux")]

use std::{
    io::ErrorKind,
    net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, TcpListener},
    os::fd::AsFd,
    process::Command,
    time::Duration,
};

use ironbgp_sys::{TcpMd5Key, install_tcp_md5_key};
use socket2::{Domain, Socket, Type};

/// Every interface this test creates starts with this.
const OWN_LINK_PREFIX: &str = "ibgpmd5";

/// The same address on both links.
const LINK_LOCAL: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);

/// Runs `ip` with these arguments and returns what it printed.
fn ip(args: &str) -> String {
    let out = Command::new("ip")
        .args(args.split_whitespace())
        .output()
        .expect("run ip");
    assert!(
        out.status.success(),
        "ip {args}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// Creates a link that has [`LINK_LOCAL`] and returns its index.
fn link(suffix: char) -> u32 {
    let name = format!("{OWN_LINK_PREFIX}{suffix}");
    ip(&format!("link add {name} type dummy"));
    ip(&format!("link set {name} up"));
    ip(&format!("addr add {LINK_LOCAL}/64 dev {name} nodad"));
    let shown = ip(&format!("-o link show dev {name}"));
    shown.split(':').next().unwrap().trim().parse().unwrap()
}

/// Whether a client on link `scope`, at [`LINK_LOCAL`], completes a handshake
/// with `port` there. A dropped SYN gets no answer (RFC 2385 §4.1), so any
/// other failure is a broken test.
fn connects(scope: u32, port: u16, key: Option<&TcpMd5Key>) -> bool {
    let at = |port| SocketAddr::V6(SocketAddrV6::new(LINK_LOCAL, port, 0, scope));
    let client = Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
    client.bind(&at(0).into()).unwrap();
    if let Some(key) = key {
        install_tcp_md5_key(client.as_fd(), IpAddr::V6(LINK_LOCAL), key).unwrap();
    }
    match client.connect_timeout(&at(port).into(), Duration::from_millis(1500)) {
        Ok(()) => true,
        Err(e) if e.kind() == ErrorKind::TimedOut => false,
        Err(e) => panic!("connect on link {scope}: {e}"),
    }
}

#[test]
#[ignore = "needs a disposable network namespace with CAP_NET_ADMIN"]
fn a_key_for_a_link_local_peer_covers_every_link() {
    for line in ip("-o link show up").lines() {
        let name = line.split(':').nth(1).unwrap().trim();
        assert_eq!(name, "lo", "not a disposable network namespace");
    }
    ip("link set lo up");
    let links = [link('a'), link('b')];

    let listen = || TcpListener::bind((Ipv6Addr::UNSPECIFIED, 0)).unwrap();
    let (keyed, unkeyed) = (listen(), listen());
    let (right, wrong): (TcpMd5Key, TcpMd5Key) =
        ("right-key".parse().unwrap(), "wrong-key".parse().unwrap());
    install_tcp_md5_key(keyed.as_fd(), IpAddr::V6(LINK_LOCAL), &right).unwrap();
    let keyed = keyed.local_addr().unwrap().port();
    let unkeyed = unkeyed.local_addr().unwrap().port();

    for scope in links {
        // The path works, so what is refused below is refused for its key.
        assert!(connects(scope, unkeyed, None), "link {scope}: no path");
        assert!(!connects(scope, keyed, None), "link {scope}: unsigned");
        assert!(!connects(scope, keyed, Some(&wrong)), "link {scope}: wrong");
        assert!(connects(scope, keyed, Some(&right)), "link {scope}: right");
        // The client's key is enforced too: it refuses an unsigned peer.
        assert!(!connects(scope, unkeyed, Some(&right)), "link {scope}");
    }
}
