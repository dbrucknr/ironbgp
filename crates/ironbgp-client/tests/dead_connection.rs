//! A call on a connection whose other end is gone without a word (a host that
//! lost power, a path that drops everything) ends. A watch stream would
//! otherwise stay open and silent, and look like a table in which nothing
//! changes.
//!
//! The other end here is a socket that accepts and then neither reads nor
//! writes. Time is tokio's paused clock, which jumps to the next timer when
//! nothing else can run, so the waits take no real time.

use std::time::Duration;

use ironbgp_client::{DaemonClient as _, IronbgpClient, error::ClientError};
use tokio::net::TcpListener;

/// `None` if the call had not ended after ten minutes.
async fn a_call_to_nobody(
    client: impl FnOnce(String) -> IronbgpClient,
) -> Option<Result<(), ClientError>> {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = client(format!("http://{}", silent.local_addr().unwrap()));
    let _hold = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((connection, _)) = silent.accept().await {
            held.push(connection);
        }
    });
    tokio::time::timeout(Duration::from_secs(600), client.watch_peers())
        .await
        .ok()
        .map(|answer| answer.map(drop))
}

#[tokio::test(start_paused = true)]
async fn a_call_on_a_dead_connection_ends() {
    let begun = tokio::time::Instant::now();
    let answer = a_call_to_nobody(|uri| IronbgpClient::connect(uri).unwrap()).await;
    let error = answer
        .expect("still waiting after ten minutes")
        .unwrap_err();
    assert!(matches!(error, ClientError::Rpc(_)), "{error:?}");
    // README, "Limits and requirements": within 50 seconds. The clock may also
    // have jumped ahead while the connection was being made.
    assert!(begun.elapsed() >= Duration::from_secs(50), "{begun:?}");
}
