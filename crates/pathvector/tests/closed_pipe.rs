//! The CLI exits quietly when the reader of its standard output closes the
//! pipe early, as `pathvector route list | head` does (issue #432).
//!
//! Before the fix, `println!` panicked on `EPIPE`: the process printed
//! "failed printing to stdout: Broken pipe" and exited 101. The expected
//! result is status 0 and nothing on standard error; `src/stdout.rs` says
//! why 0 and not 141.
//!
//! Each case must reach a write after the close. `route list` prints more
//! than a pipe holds (Linux's default is 64 KiB), so it cannot finish into a
//! pipe nobody reads; `watch routes` never finishes on its own, so it can
//! only exit through the closed pipe.

#![cfg(unix)]

use std::{
    io::{BufRead as _, BufReader, Read as _},
    process::{Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

/// Routes for `route list`: each prints a padded line of at least 80 bytes, so the
/// table is several times a 64 KiB pipe.
const ROUTES: usize = 10_000;
/// How long the process may take to exit after the reader goes. A debug
/// build connects first; it then exits at its next write.
const EXIT: Duration = Duration::from_secs(30);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_list_into_a_closed_pipe_exits_quietly() {
    let addr = pathvector_client::test_server::spawn_busy_route_server(ROUTES).await;
    let address = format!("http://{addr}");
    tokio::task::spawn_blocking(move || read_one_line_then_close(&address, &["route", "list"]))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_routes_into_a_closed_pipe_exits_quietly() {
    let addr = pathvector_client::test_server::spawn_busy_route_server(0).await;
    let address = format!("http://{addr}");
    tokio::task::spawn_blocking(move || read_one_line_then_close(&address, &["watch", "routes"]))
        .await
        .unwrap();
}

/// Runs `pathvector --address <address> <args>`, reads one line of its
/// output, closes the pipe, and checks that it exits with status 0 and says
/// nothing on standard error.
fn read_one_line_then_close(address: &str, args: &[&str]) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pathvector"));
    command
        .arg("--address")
        .arg(address)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for tls in [
        "PATHVECTOR_TLS_CA",
        "PATHVECTOR_TLS_CERT",
        "PATHVECTOR_TLS_KEY",
        "PATHVECTOR_TLS_SERVER_NAME",
    ] {
        command.env_remove(tls);
    }
    let mut child = command.spawn().expect("start pathvector");

    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut first = String::new();
    stdout.read_line(&mut first).expect("read the first line");
    assert!(!first.is_empty(), "{args:?}: no output before the close");
    // The reader goes: the pipe's only read end is closed.
    drop(stdout);

    let mut stderr = child.stderr.take().expect("piped stderr");
    let (done_tx, done) = mpsc::channel::<ExitStatus>();
    let pid = child.id();
    thread::spawn(move || {
        let _ = done_tx.send(child.wait().expect("wait for pathvector"));
    });
    let Ok(status) = done.recv_timeout(EXIT) else {
        // Still writing, or stuck: neither is an exit.
        let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
        panic!("{args:?}: still running {EXIT:?} after the reader closed the pipe");
    };
    let mut said = String::new();
    stderr.read_to_string(&mut said).expect("read stderr");
    assert!(
        status.success(),
        "{args:?}: exited {status} after the reader closed the pipe; stderr: {said}"
    );
    assert!(said.is_empty(), "{args:?}: stderr: {said}");
}
