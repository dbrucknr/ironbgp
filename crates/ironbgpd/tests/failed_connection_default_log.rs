//! Issue #636: a peer that refuses the daemon's connection is in the log with
//! nothing configured, `RUST_LOG` unset (ADR-079's default filter, ADR-095).
//!
//! The session crate's tests check what the line says and how often it is
//! written; this one runs the binary, so that the filter is the daemon's own.
//!
//! Linux only: elsewhere a closed port can't be reserved, and macOS may drop a
//! SYN rather than refuse it (`ClosedPort`).

#![cfg(target_os = "linux")]

mod common;

use std::{
    fs,
    process::Stdio,
    time::{Duration, Instant},
};

use common::{ClosedPort, Site, free_port, static_peer};

/// Runs the daemon until its log holds a line with `text`, and returns that
/// line. `None` if the daemon ended first (a port it chose was taken).
fn line_from_a_run(site: &Site, text: &str) -> Option<String> {
    site.write_config(free_port());
    let log = site.dir.path().join("stdout");
    let mut child = site
        .command()
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .stdout(fs::File::create(&log).unwrap())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let hang_guard = Instant::now() + Duration::from_secs(60);
    let found = loop {
        let said = fs::read_to_string(&log).unwrap();
        // Only whole lines: the last may be half written.
        let whole = said.rsplit_once('\n').map_or("", |(whole, _)| whole);
        if let Some(line) = whole.lines().find(|l| l.contains(text)) {
            break Some(line.to_owned());
        }
        if child.try_wait().unwrap().is_some() {
            break None;
        }
        if Instant::now() > hang_guard {
            let _ = child.kill();
            let _ = child.wait();
            panic!("no {text:?} line:\n{said}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let _ = child.kill();
    let _ = child.wait();
    found
}

#[test]
fn a_refused_connection_is_logged_with_rust_log_unset() {
    let closed = ClosedPort::bind();
    let peer = static_peer("127.0.0.1", 65002)
        + &format!("port = {}\nconnect_retry_time = 33\n", closed.port());
    let site = Site::new(peer);
    let line = (0..5)
        .find_map(|_| line_from_a_run(&site, "connection to the peer failed"))
        .expect("the daemon ended at every start");
    for part in [
        " INFO ",
        "session{peer=127.0.0.1 peer_as=65002}",
        "ironbgpd::session",
        "fsm_state=Connect",
        "cause=\"could not connect: Connection refused (os error 111)\"",
        "failures=1",
    ] {
        assert!(line.contains(part), "no {part:?} in: {line}");
    }
    // RFC 4271 §10: `connect_retry_time` times a factor from 0.75 to 1.0, so
    // 24.75 to 33 s, shown to a tenth of a second.
    let wait: f64 = line
        .split_once("next_attempt=\"in ")
        .and_then(|(_, rest)| rest.split_once("s\""))
        .and_then(|(wait, _)| wait.parse().ok())
        .unwrap_or_else(|| panic!("no next attempt in: {line}"));
    assert!((24.7..=33.0).contains(&wait), "{wait} s in: {line}");
}
