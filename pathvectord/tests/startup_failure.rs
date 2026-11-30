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

fn free_port() -> u16 {
    TcpListener::bind("0.0.0.0:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A port that stays taken while the listener lives.
fn taken_port() -> (TcpListener, u16) {
    let listener = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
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
    let path = dir.join("pathvectord.toml");
    std::fs::write(&path, config).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pathvectord"))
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
    let health = free_port();
    let config = config(grpc, free_port(), health);
    assert_eq!(exit_code(dir.path(), &config, Some(health)), Some(1));
}

#[test]
fn a_taken_health_port_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let health = taken.local_addr().unwrap().port();
    let config = config(free_port(), free_port(), health);
    // Whatever holds the port is not the daemon, so it is not asked.
    assert_eq!(exit_code(dir.path(), &config, None), Some(1));
}

#[test]
fn both_bgp_ports_taken_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let (_v4, bgp) = taken_port();
    let v6 = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).unwrap();
    v6.set_only_v6(true).unwrap();
    v6.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), bgp).into())
        .unwrap();
    v6.listen(1).unwrap();
    let health = free_port();
    let config = config(free_port(), bgp, health);
    assert_eq!(exit_code(dir.path(), &config, Some(health)), Some(1));
}
