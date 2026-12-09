//! The CLI exits quietly when the reader of its standard output closes the
//! pipe early, as `pathvector route list | head` does (issue #432).
//!
//! Before the fix, `println!` panicked on `EPIPE`: the process printed
//! "failed printing to stdout: Broken pipe" and exited 101. The expected
//! result is status 0 and nothing on standard error; `src/stdout.rs` says
//! why 0 and not 141.
//!
//! The test closes the pipe's only read end before the server answers
//! (`spawn_gated_route_server`), so the program's first line of output is
//! already a write into a closed pipe. This does not depend on how much a
//! pipe holds, nor on how the test and the program are scheduled.

#![cfg(unix)]

use std::{
    io::Read as _,
    process::{Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

/// How long the process may take to exit after the server answers. A debug
/// build connects first; it then exits at its first write.
const EXIT: Duration = Duration::from_secs(30);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_list_into_a_closed_pipe_exits_quietly() {
    run_into_a_closed_pipe(3, &["route", "list"]).await;
}

/// `watch routes` never ends on its own: only the closed pipe can end it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_routes_into_a_closed_pipe_exits_quietly() {
    run_into_a_closed_pipe(0, &["watch", "routes"]).await;
}

async fn run_into_a_closed_pipe(routes: usize, args: &'static [&'static str]) {
    let (open, gate) = tokio::sync::watch::channel(false);
    let addr = pathvector_client::test_server::spawn_gated_route_server(routes, gate).await;
    let address = format!("http://{addr}");
    tokio::task::spawn_blocking(move || {
        close_then_answer(&address, args, || {
            open.send(true).expect("the server is gone");
        });
    })
    .await
    .unwrap();
}

/// Runs `pathvector --address <address> <args>` with its standard output
/// piped, closes the read end, then calls `answer` to let the server reply.
/// Checks that the program exits with status 0 and says nothing on standard
/// error.
fn close_then_answer(address: &str, args: &[&str], answer: impl FnOnce()) {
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

    // The reader goes before there is anything to read.
    drop(child.stdout.take().expect("piped stdout"));
    answer();

    let mut stderr = child.stderr.take().expect("piped stderr");
    let (done_tx, done) = mpsc::channel::<ExitStatus>();
    let pid = child.id();
    thread::spawn(move || {
        let _ = done_tx.send(child.wait().expect("wait for pathvector"));
    });
    let Ok(status) = done.recv_timeout(EXIT) else {
        // Still writing, or stuck: neither is an exit.
        let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
        panic!("{args:?}: still running {EXIT:?} after the server answered a closed pipe");
    };
    let mut said = String::new();
    stderr.read_to_string(&mut said).expect("read stderr");
    assert!(
        status.success(),
        "{args:?}: exited {status} with its output closed; stderr: {said}"
    );
    assert!(said.is_empty(), "{args:?}: stderr: {said}");
}
