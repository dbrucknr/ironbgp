//! How a test tells a mock peer that it has seen what it was waiting for, so
//! that the mock can go on.
//!
//! A mock that holds a state for a fixed time instead gives the test a window
//! to observe it, which a loaded machine misses: the test then reports a route
//! that never appeared, or a session that was never established (#598).

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use ironbgp_session::{framing::BgpCodec, message::BgpMessage};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::watch,
};
use tokio_util::codec::Framed;

use crate::keepalive_every;

/// Where a mock listens for the cue, inside its container.
const CONTROL_PORT: u16 = 1790;

/// The mock's side. Once given, the cue holds for every later connection too.
#[derive(Clone)]
pub struct Cue(watch::Receiver<bool>);

impl Cue {
    /// Listens for the cue. Call it before the mock's BGP listener is bound,
    /// which is what its container's healthcheck looks for.
    ///
    /// # Panics
    ///
    /// Panics if the control port cannot be bound.
    pub async fn listen() -> Self {
        let listener = TcpListener::bind(("0.0.0.0", CONTROL_PORT))
            .await
            .expect("bind the control port");
        let (given, cue) = watch::channel(false);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let mut line = String::new();
                if BufReader::new(stream).read_line(&mut line).await.is_ok() && line == "go\n" {
                    println!("the test gave the cue");
                    given.send_replace(true);
                }
            }
        });
        Self(cue)
    }

    /// Keeps the session up until the cue, sending a KEEPALIVE every
    /// `keepalive` (`None` with a hold time of zero, RFC 4271 §4.4). Whether
    /// the session is still up then.
    pub async fn hold_until(
        &mut self,
        framed: &mut Framed<TcpStream, BgpCodec>,
        keepalive: Option<Duration>,
    ) -> bool {
        let mut timer = keepalive_every(keepalive.unwrap_or(Duration::from_secs(3600)));
        loop {
            tokio::select! {
                given = async { self.0.wait_for(|given| *given).await.is_ok() } => return given,
                _ = timer.tick(), if keepalive.is_some() => {
                    if framed.send(BgpMessage::Keepalive).await.is_err() {
                        return false;
                    }
                }
                message = framed.next() => {
                    if !matches!(message, Some(Ok(_))) {
                        println!("the session ended before the cue: {message:?}");
                        return false;
                    }
                }
            }
        }
    }
}

/// The test's side: gives the mock in `container` its cue.
///
/// # Panics
///
/// Panics if it cannot be delivered.
pub fn give_cue(container: &str) {
    crate::docker_exec(
        container,
        &[
            "sh",
            "-c",
            &format!("echo go | nc -N 127.0.0.1 {CONTROL_PORT}"),
        ],
    );
}
