//! `lab/common/hosts/burst.py cycles` against an exporter that refuses every mark
//! (HTTP 503 forever, as when `marks.log` cannot be replayed): it must stop
//! within its `--mark-deadline` with the exporter's reason, withdraw the
//! target's route it blocked, and exit non-zero, never retry for good with
//! the target blocked. Runs `python3` and a fake `ironbgp` client (a shell
//! script recording its arguments); no lab needed.
//!
//! And `burst.py load` / `unload` against a fake `docker` (standing in for
//! grpcurl) that refuses requests over a size, as the daemon refuses one over
//! its decode limit: every route is sent once, in order, in requests that fit.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const REASON: &str = "marks.log: line 3 is not a mark";

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ironbgp-burst-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// An exporter answering every request 503 with `REASON`. Returns its URL.
fn refusing_exporter() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            let _ = write!(
                s,
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{REASON}",
                REASON.len()
            );
        }
    });
    url
}

/// A fake `ironbgp` client: appends its arguments to `calls`; fails a
/// withdraw when `fail_withdraw`.
fn fake_cli(dir: &Path, fail_withdraw: bool) -> PathBuf {
    let cli = dir.join("ironbgp");
    let calls = dir.join("calls");
    let fail = if fail_withdraw {
        r#"case "$2" in withdraw) echo "speaker unreachable" >&2; exit 1;; esac"#
    } else {
        ""
    };
    std::fs::write(
        &cli,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n{fail}\nexit 0\n",
            calls.display()
        ),
    )
    .unwrap();
    let mut p = std::fs::metadata(&cli).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut p, 0o755);
    std::fs::set_permissions(&cli, p).unwrap();
    cli
}

/// Runs `burst.py cycles` (one cycle, `--mark-deadline 1`); kills it at 30 s.
/// Returns (exit success, stderr, calls made, elapsed).
fn burst(dir: &Path, cli: &Path, url: &str) -> (bool, String, String, Duration) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab/common/hosts/burst.py");
    let t0 = Instant::now();
    let mut child = Command::new("python3")
        .arg(script)
        .args(["cycles", "--n", "1", "--hold", "0", "--gap", "0"])
        .args(["--mark-deadline", "1", "--dst", "203.0.113.10"])
        .env("IRONBGP_OBS_CLI", cli)
        .env("IRONBGP_OBS_PROBE_URL", url)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("python3");
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if t0.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("burst.py still running after 30 s: it retries the mark for good");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let elapsed = t0.elapsed();
    let mut err = String::new();
    child.stderr.unwrap().read_to_string(&mut err).unwrap();
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
    (status.success(), err, calls, elapsed)
}

#[test]
fn a_mark_refused_for_good_stops_the_run_and_withdraws_the_block() {
    let dir = scratch("refused");
    let cli = fake_cli(&dir, false);
    let (ok, err, calls, elapsed) = burst(&dir, &cli, &refusing_exporter());
    assert!(!ok, "exit 0; stderr: {err}");
    assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
    assert!(err.contains(REASON), "no reason in: {err}");
    assert!(err.contains("--mark-deadline"), "{err}");
    let calls: Vec<&str> = calls.lines().collect();
    assert_eq!(
        calls,
        [
            "route originate 203.0.113.10/32 --next-hop 198.51.100.2 --community 64496:666",
            "route withdraw 203.0.113.10/32",
        ],
        "stderr: {err}"
    );
    assert!(err.contains("withdrew 203.0.113.10/32"), "{err}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_withdrawal_that_fails_is_reported() {
    let dir = scratch("withdraw-fails");
    let cli = fake_cli(&dir, true);
    let (ok, err, calls, _) = burst(&dir, &cli, &refusing_exporter());
    assert!(!ok);
    assert!(calls.contains("route withdraw 203.0.113.10/32"), "{calls}");
    assert!(err.contains("could not withdraw 203.0.113.10/32"), "{err}");
    assert!(err.contains("speaker unreachable"), "{err}");
    assert!(err.contains("may still be blocked"), "{err}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A fake `docker` standing in for `docker run … grpcurl`: reads the request
/// from stdin; once `fail_after` requests were applied, fails every request
/// with `Unavailable`; refuses a request of more than `limit` items as
/// ironbgpd refuses one over its decode limit (nothing applied); and
/// otherwise appends a line per applied request to `requests`: the number of
/// items, then the first and the last prefix.
fn fake_docker(dir: &Path, limit: usize, fail_after: usize) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let docker = bin.join("docker");
    let requests = dir.join("requests").display().to_string();
    std::fs::write(
        &docker,
        format!(
            r#"#!/usr/bin/env python3
import json, sys
req = json.load(sys.stdin)
items = req.get("routes") or req.get("prefixes")
pfx = [i["prefix"] if isinstance(i, dict) else i for i in items]
try:
    applied = len(open({requests:?}).read().splitlines())
except FileNotFoundError:
    applied = 0
if applied >= {fail_after}:
    sys.stderr.write("ERROR:\n  Code: Unavailable\n  Message: connection refused\n")
    sys.exit(1)
if len(items) > {limit}:
    sys.stderr.write("ERROR:\n  Code: OutOfRange\n  Message: Error, decoded message length too "
                     "large: found 5392304 bytes, the limit is: 4194304 bytes\n")
    sys.exit(1)
with open({requests:?}, "a") as f:
    f.write(f"{{len(items)}} {{pfx[0]}} {{pfx[-1]}}\n")
print(json.dumps({{"count": len(items)}}))
"#
        ),
    )
    .unwrap();
    let mut p = std::fs::metadata(&docker).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut p, 0o755);
    std::fs::set_permissions(&docker, p).unwrap();
    bin
}

/// Runs `burst.py <args>` with the fake `docker` first on `PATH`. Returns
/// (exit success, stdout, stderr, the requests applied).
fn burst_load(dir: &Path, bin: &Path, args: &[&str]) -> (bool, String, String, Vec<String>) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab/common/hosts/burst.py");
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new("python3")
        .arg(script)
        .args(args)
        .env("PATH", path)
        .output()
        .expect("python3");
    let requests = std::fs::read_to_string(dir.join("requests")).unwrap_or_default();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        requests.lines().map(str::to_owned).collect(),
    )
}

/// The first and last prefix of an applied request, as addresses.
fn ends(request: &str) -> (Ipv4Addr, Ipv4Addr) {
    let f: Vec<&str> = request.split(' ').collect();
    let addr = |s: &str| s.trim_end_matches("/32").parse::<Ipv4Addr>().unwrap();
    (addr(f[1]), addr(f[2]))
}

/// `load` sends the table in requests of at most `--batch` routes, and splits
/// a request the daemon refuses as over its decode limit (refused before any
/// of it is applied) until it fits: every route is sent once, in order,
/// whatever the batch size. Before, one request carried the whole table, and
/// the daemon refused any `--count` above about 100,000 outright.
#[test]
fn load_splits_a_table_into_requests_that_fit() {
    let dir = scratch("load-split");
    // Batches of 10,000; the fake daemon refuses more than 3,000.
    let bin = fake_docker(&dir, 3000, usize::MAX);
    let args = [
        "load",
        "--count",
        "25000",
        "--batch",
        "10000",
        "--range",
        "100.64.0.0/10",
    ];
    let (ok, out, err, requests) = burst_load(&dir, &bin, &args);
    assert!(ok, "stderr: {err}");
    assert!(
        out.contains("originated 25000 routes in 10 requests"),
        "{out}"
    );
    // Each 10,000 is split to 5,000 and then to 2,500; the last 5,000 once.
    let sizes: Vec<usize> = requests
        .iter()
        .map(|r| r.split(' ').next().unwrap().parse().unwrap())
        .collect();
    assert_eq!(sizes, [2500; 10], "{requests:?}");
    // In order and contiguous, each route once: 100.64.0.1 to 100.64.97.168.
    let mut next = u32::from(Ipv4Addr::new(100, 64, 0, 1));
    for r in &requests {
        let (first, last) = ends(r);
        assert_eq!(u32::from(first), next, "{requests:?}");
        next = u32::from(last) + 1;
    }
    assert_eq!(Ipv4Addr::from(next - 1), Ipv4Addr::new(100, 64, 97, 168));
    let _ = std::fs::remove_dir_all(dir);
}

/// `unload` withdraws in the same batches.
#[test]
fn unload_withdraws_in_batches() {
    let dir = scratch("unload-batches");
    let bin = fake_docker(&dir, usize::MAX, usize::MAX);
    let (ok, out, err, requests) = burst_load(
        &dir,
        &bin,
        &["unload", "--count", "3000", "--batch", "1000"],
    );
    assert!(ok, "stderr: {err}");
    assert!(out.contains("withdrew 3000 routes in 3 requests"), "{out}");
    assert_eq!(
        requests,
        [
            "1000 198.18.0.1/32 198.18.3.232/32",
            "1000 198.18.3.233/32 198.18.7.208/32",
            "1000 198.18.7.209/32 198.18.11.184/32",
        ]
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// Any other error stops the run with the daemon's reason and what was
/// applied before it. So does a single route refused as too large: the split
/// ends at one route, never in a loop.
#[test]
fn load_stops_on_an_error_it_cannot_split() {
    let dir = scratch("load-error");
    let bin = fake_docker(&dir, usize::MAX, 2);
    let (ok, _, err, requests) =
        burst_load(&dir, &bin, &["load", "--count", "5000", "--batch", "1000"]);
    assert!(!ok);
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(err.contains("Unavailable"), "{err}");
    assert!(err.contains("2000 applied in 2 requests"), "{err}");
    let _ = std::fs::remove_dir_all(dir);

    let dir = scratch("load-one-too-large");
    let bin = fake_docker(&dir, 0, usize::MAX);
    let (ok, _, err, requests) = burst_load(&dir, &bin, &["load", "--count", "4", "--batch", "4"]);
    assert!(!ok);
    assert!(requests.is_empty(), "{requests:?}");
    assert!(err.contains("decoded message length too large"), "{err}");
    let _ = std::fs::remove_dir_all(dir);
}
