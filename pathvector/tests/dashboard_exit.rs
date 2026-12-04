//! The dashboard, run as a program in a pseudo-terminal, exits when `q` is
//! pressed (issue #418).
//!
//! Before the fix the keyboard was read on a `spawn_blocking` thread that
//! stopped only when it failed to pass on a key. After `q` it waited for
//! another key, and the Tokio runtime's shutdown waited for it, so the
//! process ran on until a key and Enter arrived. Only a real terminal shows
//! this: unit tests feed keys as a stream and have no such thread.

#![cfg(unix)]

use std::{
    io::{Read as _, Write as _},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

/// How long the dashboard may take to start and draw its first frame: a debug
/// build connects and subscribes first.
const START: Duration = Duration::from_secs(30);
/// How long the process may take to exit after `q`. A fixed process exits in
/// well under a second; before the fix it never exited on its own.
const EXIT: Duration = Duration::from_secs(5);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashboard_exits_after_q_without_further_input() {
    let addr = pathvector_client::test_server::spawn_quiet_watch_server().await;
    tokio::task::spawn_blocking(move || run_and_quit(&format!("http://{addr}")))
        .await
        .unwrap();
}

fn run_and_quit(address: &str) {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open a pty");
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_pathvector"));
    command.args(["--address", address, "dashboard"]);
    for tls in [
        "PATHVECTOR_TLS_CA",
        "PATHVECTOR_TLS_CERT",
        "PATHVECTOR_TLS_KEY",
        "PATHVECTOR_TLS_SERVER_NAME",
    ] {
        command.env_remove(tls);
    }
    let mut child = pair
        .slave
        .spawn_command(command)
        .expect("start the dashboard");
    drop(pair.slave);

    // The pty's output, read on a thread so that waiting has a deadline.
    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let (output_tx, output) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            if output_tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut seen = Vec::new();
    let started = Instant::now();
    while !contains(&seen, b"Live") {
        let Some(left) = START.checked_sub(started.elapsed()) else {
            let _ = child.kill();
            panic!(
                "the dashboard did not draw within {START:?}: {}",
                String::from_utf8_lossy(&seen)
            );
        };
        if let Ok(chunk) = output.recv_timeout(left) {
            seen.extend(chunk);
        }
    }

    let mut writer = pair.master.take_writer().expect("pty writer");
    writer.write_all(b"q").expect("press q");
    writer.flush().expect("flush q");
    let pressed = Instant::now();

    while pressed.elapsed() < EXIT {
        if let Some(status) = child.try_wait().expect("child status") {
            assert!(status.success(), "the dashboard exited with {status:?}");
            return;
        }
        // Keep the pty drained so the child never blocks writing to it.
        while output.try_recv().is_ok() {}
        thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    panic!("the dashboard was still running {EXIT:?} after q");
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}
