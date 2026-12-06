//! The probe exporter as a process (`pathvector-lab probe-exporter`): what
//! its files and HTTP endpoints do across runs and on a failing disk.
//!
//! `PV_LAB_EXPORTER_BIN` runs another build instead of this one (to show a
//! test fails on an earlier version).

#![allow(clippy::format_push_string)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const TARGET: &str = "203.0.113.10";
const CONTROL: &str = "203.0.113.11";

struct Exporter {
    child: Child,
    port: u16,
}

impl Drop for Exporter {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("pv-exporter-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn start(dir: &Path) -> Exporter {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let bin = std::env::var("PV_LAB_EXPORTER_BIN")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_pathvector-lab").into());
    let child = Command::new(bin)
        .args(["probe-exporter", "--settle", "0.5", "--dir"])
        .arg(dir)
        .args(["--listen", &format!("127.0.0.1:{port}")])
        .args(["--pair", &format!("{TARGET}={CONTROL}")])
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let e = Exporter { child, port };
    let until = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < until, "exporter did not listen");
        std::thread::sleep(Duration::from_millis(20));
    }
    e
}

fn http(e: &Exporter, req: &str) -> (u16, String) {
    let mut c = TcpStream::connect(("127.0.0.1", e.port)).unwrap();
    c.write_all(req.as_bytes()).unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).unwrap();
    let code = out[9..12].parse().unwrap();
    let body = out.split_once("\r\n\r\n").map_or("", |b| b.1).to_string();
    (code, body)
}

fn mark(e: &Exporter, op: &str, t: f64) -> u16 {
    let body = format!(r#"{{"dst":"{TARGET}","op":"{op}","t":{t}}}"#);
    let req = format!(
        "POST /mark HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    http(e, &req).0
}

fn metric(e: &Exporter, name: &str) -> f64 {
    let (_, body) = http(e, "GET /metrics HTTP/1.1\r\n\r\n");
    body.lines()
        .filter(|l| l.starts_with(name) && !l.starts_with('#'))
        .filter_map(|l| l.rsplit_once(' ')?.1.parse::<f64>().ok())
        .sum()
}

/// A run's logs: the sender's start line at `t0`, then `n` ticks (target and
/// control every 10 ms, all delivered) and one more sent, with the sink's log
/// to match.
fn write_run(dir: &Path, t0: f64, n: u64) {
    let mut sent = format!(
        "{{\"event\":\"start\",\"rate\":100,\"dsts\":[\"{TARGET}\",\"{CONTROL}\"],\"t\":{t0}}}\n"
    );
    let mut recv = format!("{{\"event\":\"start\",\"port\":9000,\"tcp_port\":9001,\"t\":{t0}}}\n");
    #[allow(clippy::cast_precision_loss)]
    for q in 0..n {
        let t = t0 + 0.001 + q as f64 * 0.01;
        for dst in [TARGET, CONTROL] {
            sent.push_str(&format!(
                "{{\"event\":\"sent\",\"dst\":\"{dst}\",\"seq\":{q},\"t\":{t}}}\n"
            ));
            recv.push_str(&format!(
                "{{\"event\":\"recv\",\"dst\":\"{dst}\",\"seq\":{q},\"t_sent\":{t},\"t\":{}}}\n",
                t + 0.0002
            ));
        }
    }
    // The sender is still running: its next tick is sent, not yet received.
    #[allow(clippy::cast_precision_loss)]
    let t = t0 + 0.001 + n as f64 * 0.01;
    for dst in [TARGET, CONTROL] {
        sent.push_str(&format!(
            "{{\"event\":\"sent\",\"dst\":\"{dst}\",\"seq\":{n},\"t\":{t}}}\n"
        ));
    }
    // Replaced whole (by rename), so the exporter never sees a log shrink: a
    // new run is told only by its first line.
    for (name, text) in [("sent.log", sent), ("recv.log", recv)] {
        let tmp = dir.join(format!("{name}.tmp"));
        std::fs::write(&tmp, text).unwrap();
        std::fs::rename(&tmp, dir.join(name)).unwrap();
    }
}

fn wait_for(e: &Exporter, name: &str, want: f64) {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let v = metric(e, name);
        if (v - want).abs() < 1e-9 {
            return;
        }
        assert!(Instant::now() < until, "{name} = {v}, want {want}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn marks_of_an_earlier_run_are_not_judged_against_a_new_one() {
    let dir = scratch("runs");
    // Run 1: a block and an unblock marked.
    write_run(&dir, 1000.0, 100);
    {
        let e = start(&dir);
        wait_for(&e, "pv_lab_probe_received_total", 200.0);
        assert_eq!(mark(&e, "block", 1000.6), 200);
        assert_eq!(mark(&e, "unblock", 1000.8), 200);
        wait_for(&e, "pv_lab_probe_marks_total", 2.0);
    }
    // Redeploy: the source and sink start new logs (here already longer than
    // the old ones, so no shrink is ever seen); the exporter starts again.
    write_run(&dir, 5000.0, 300);
    let e = start(&dir);
    wait_for(&e, "pv_lab_probe_received_total", 600.0);
    assert_eq!(
        metric(&e, "pv_lab_probe_marks_total"),
        0.0,
        "run 1's marks replayed"
    );
    assert_eq!(metric(&e, "pv_lab_probe_pending"), 0.0);
    assert_eq!(metric(&e, "pv_lab_probe_unresolved_total"), 0.0);
    // And run 2's own marks are judged, live and offline (the report judges
    // run 2's marks alone).
    assert_eq!(mark(&e, "block", 5002.6), 200);
    assert_eq!(mark(&e, "unblock", 5002.8), 200);
    wait_for(&e, "pv_lab_probe_marks_total", 2.0);
    // Run 2 goes on (the same first line, longer), so its windows are final.
    write_run(&dir, 5000.0, 600);
    wait_for(&e, "pv_lab_probe_received_total", 1200.0);
    wait_for(&e, "pv_lab_probe_pending", 0.0);
    let (_, cycles) = http(&e, "GET /cycles HTTP/1.1\r\n\r\n");
    let live: serde_json::Value = serde_json::from_str(&cycles).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_pathvector-lab"))
        .args(["probe-judge", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    assert!(out.status.success());
    let offline: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let ts = |rows: &serde_json::Value| -> Vec<f64> {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|r| r["t"].as_f64().unwrap())
            .collect()
    };
    assert_eq!(ts(&live), vec![5002.6, 5002.8]);
    assert_eq!(ts(&offline["rows"]), vec![5002.6, 5002.8]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_mark_before_the_sender_has_started_is_refused() {
    let dir = scratch("no-run");
    let e = start(&dir);
    assert_eq!(mark(&e, "block", 1000.6), 503);
    assert_eq!(metric(&e, "pv_lab_probe_marks_total"), 0.0);
    assert!(!dir.join("marks.log").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_new_run_under_a_running_exporter_starts_the_judgement_over() {
    let dir = scratch("live-runs");
    write_run(&dir, 1000.0, 100);
    let e = start(&dir);
    wait_for(&e, "pv_lab_probe_received_total", 200.0);
    assert_eq!(mark(&e, "block", 1000.6), 200);
    wait_for(&e, "pv_lab_probe_marks_total", 1.0);
    // A new run whose logs are longer than the old ones by the next read.
    write_run(&dir, 5000.0, 300);
    wait_for(&e, "pv_lab_probe_received_total", 600.0);
    assert_eq!(metric(&e, "pv_lab_probe_marks_total"), 0.0);
    assert_eq!(metric(&e, "pv_lab_probe_pending"), 0.0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_mark_that_cannot_be_kept_is_refused_and_not_applied() {
    let dir = scratch("persist");
    write_run(&dir, 1000.0, 100);
    // marks.log cannot be written: a directory stands in its place.
    std::fs::create_dir(dir.join("marks.log")).unwrap();
    let e = start(&dir);
    wait_for(&e, "pv_lab_probe_received_total", 200.0);
    let code = mark(&e, "block", 1000.6);
    assert!((500..600).contains(&code), "status {code}");
    assert_eq!(metric(&e, "pv_lab_probe_marks_total"), 0.0);
    assert_eq!(metric(&e, "pv_lab_probe_mark_persist_failures_total"), 1.0);
    let _ = std::fs::remove_dir_all(&dir);
}
