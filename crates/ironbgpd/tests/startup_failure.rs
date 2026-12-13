//! Issue #235: each startup failure ends the real process with status 1, and
//! `/readyz` never answers 200 on the way.
//!
//! The in-process side is `src/daemon/supervision_tests.rs`. An unavailable
//! kernel route writer cannot be provoked from outside, so it is only there.

use std::{
    io::{Read, Write},
    net::{Ipv6Addr, SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[path = "common/ports.rs"]
mod ports;

use ports::free_ports;

/// A port that stays taken while the listener lives.
fn taken_port() -> (TcpListener, u16) {
    let listener = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// A port held on both `0.0.0.0` and `[::]` (IPv6-only). The kernel picks
/// the IPv4 port; the same IPv6 port may already be held by another test
/// running in parallel, so a port whose IPv6 bind fails is skipped rather
/// than unwrapped.
fn taken_dual_stack_port() -> (TcpListener, socket2::Socket, u16) {
    for _ in 0..100 {
        let (v4, port) = taken_port();
        let v6 = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).unwrap();
        v6.set_only_v6(true).unwrap();
        if v6
            .bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())
            .is_ok()
        {
            v6.listen(1).unwrap();
            return (v4, v6, port);
        }
    }
    panic!("no port was free on both IPv4 and IPv6 in 100 tries");
}

fn answers_ready(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(100)) else {
        return false;
    };
    let mut response = String::new();
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.write_all(b"GET /readyz HTTP/1.1\r\n\r\n");
    let _ = stream.read_to_string(&mut response);
    response.starts_with("HTTP/1.1 200 ")
}

/// Runs the daemon on `config` and returns its exit code, failing if it keeps
/// running or ever reports ready on `health_port`.
fn exit_code(dir: &Path, config: &str, health_port: Option<u16>) -> Option<i32> {
    let path = dir.join("ironbgpd.toml");
    std::fs::write(&path, config).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
        .arg(&path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        let ready = health_port.is_some_and(answers_ready);
        if ready || Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the daemon did not exit; reported ready: {ready}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn config(grpc: u16, bgp: u16, health: u16) -> String {
    format!(
        "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\ngrpc_port = {grpc}\n\
         bgp_port = {bgp}\nhealth_port = {health}\nfib_table = 4242\nnext_hop_table = 4242\n"
    )
}

#[test]
fn an_invalid_configuration_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        exit_code(dir.path(), "[daemon]\nlocal_as = 0\n", None),
        Some(1)
    );
}

#[test]
fn a_taken_management_port_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    // The management API's default address; see `supervision_tests.rs`.
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let grpc = taken.local_addr().unwrap().port();
    let [bgp, health] = free_ports();
    let config = config(grpc, bgp, health);
    assert_eq!(exit_code(dir.path(), &config, Some(health)), Some(1));
}

#[test]
fn a_taken_health_port_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let health = taken.local_addr().unwrap().port();
    let [grpc, bgp] = free_ports();
    let config = config(grpc, bgp, health);
    // Whatever holds the port is not the daemon, so it is not asked.
    assert_eq!(exit_code(dir.path(), &config, None), Some(1));
}

#[test]
fn both_bgp_ports_taken_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let (_v4, _v6, bgp) = taken_dual_stack_port();
    let [grpc, health] = free_ports();
    let config = config(grpc, bgp, health);
    assert_eq!(exit_code(dir.path(), &config, Some(health)), Some(1));
}

/// `config` with one static peer, at `peer_port` on loopback.
fn with_peer(config: &str, peer_port: u16) -> String {
    format!("{config}\n[[peers]]\naddress = \"127.0.0.1\"\nremote_as = 65002\nport = {peer_port}\n")
}

/// Issue #233: a daemon that cannot bind what it must listen on has dialled
/// nobody. The peer is the test's own listener; a dial by the daemon, however
/// brief, completes in its backlog, which `accept` then shows.
fn assert_exits_without_dialling(dir: &Path, config: impl FnOnce(u16) -> String, health: u16) {
    let (peer, port) = taken_port();
    peer.set_nonblocking(true).unwrap();
    assert_eq!(
        exit_code(dir, &with_peer(&config(port), port), Some(health)),
        Some(1)
    );
    assert!(peer.accept().is_err(), "a session was dialled");
}

#[test]
fn a_taken_management_port_is_found_before_any_session_dials() {
    let dir = tempfile::tempdir().unwrap();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let grpc = taken.local_addr().unwrap().port();
    let [bgp, health] = free_ports();
    assert_exits_without_dialling(dir.path(), |_| config(grpc, bgp, health), health);
}

#[test]
fn a_taken_health_port_is_found_before_any_session_dials() {
    let dir = tempfile::tempdir().unwrap();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let health = taken.local_addr().unwrap().port();
    let [grpc, bgp] = free_ports();
    assert_exits_without_dialling(dir.path(), |_| config(grpc, bgp, health), health);
}

#[test]
fn taken_bgp_ports_are_found_before_any_session_dials() {
    let dir = tempfile::tempdir().unwrap();
    let (_v4, _v6, bgp) = taken_dual_stack_port();
    let [grpc, health] = free_ports();
    assert_exits_without_dialling(dir.path(), |_| config(grpc, bgp, health), health);
}

/// With one peer, which the test listens as, and an unwritable `fib_journal`.
/// `ports` are the gRPC, BGP and health ports.
#[cfg(target_os = "linux")]
fn journal_config(dir: &Path, peer: u16, [grpc, bgp, health]: [u16; 3], extra: &str) -> String {
    format!(
        "{}fib_journal = \"{}\"\n{extra}\n[[peers]]\naddress = \"127.0.0.1\"\n\
         remote_as = 65002\nport = {peer}\n",
        config(grpc, bgp, health),
        dir.join("no-such-directory/journal").display(),
    )
}

/// Routes that cannot be recorded are not installed, so the daemon does not
/// start: no session is dialled and it says what to do.
#[cfg(target_os = "linux")]
#[test]
fn an_unwritable_route_journal_stops_startup_before_any_session() {
    let dir = tempfile::tempdir().unwrap();
    let (peer, port) = taken_port();
    peer.set_nonblocking(true).unwrap();
    let path = dir.path().join("ironbgpd.toml");
    std::fs::write(&path, journal_config(dir.path(), port, free_ports(), "")).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
        .arg(&path)
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(1));
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for expected in [
        "no-such-directory/journal",
        "fib_journal",
        "fib_install = false",
    ] {
        assert!(said.contains(expected), "{expected}: {said}");
    }
    assert!(peer.accept().is_err(), "a session was dialled");
}

#[cfg(target_os = "linux")]
#[test]
fn without_route_installation_no_journal_is_needed() {
    // The ports are released for the daemon to bind, and another process can
    // take one first. Only a start the daemon reports that for is repeated.
    const ATTEMPTS: usize = 3;
    let dir = tempfile::tempdir().unwrap();
    let (_peer, port) = taken_port();
    let path = dir.path().join("ironbgpd.toml");
    let log = dir.path().join("ironbgpd.log");
    for attempt in 1..=ATTEMPTS {
        let ports @ [_, _, health] = free_ports();
        let config = journal_config(dir.path(), port, ports, "fib_install = false");
        std::fs::write(&path, config).unwrap();
        let out = std::fs::File::create(&log).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_ironbgpd"))
            .arg(&path)
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut ready = false;
        while !ready && Instant::now() < deadline && child.try_wait().unwrap().is_none() {
            ready = answers_ready(health);
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        if ready {
            return;
        }
        let said = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            said.contains("Address already in use") && attempt < ATTEMPTS,
            "the daemon did not become ready (start {attempt}):\n{said}"
        );
        eprintln!("start {attempt}: a port was taken; trying others");
    }
}

#[test]
fn requiring_the_fib_without_installing_routes_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let [grpc, bgp, health] = free_ports();
    let config = format!(
        "{}fib_required = true\nfib_install = false\n",
        config(grpc, bgp, health)
    );
    assert_eq!(exit_code(dir.path(), &config, None), Some(1));
}
