//! The operating system's requests to stop, as messages.
//!
//! The only code in the daemon that knows about signals. It turns SIGINT and
//! SIGTERM into [`Signal`] values on a channel, so what answers them is
//! driven in tests by sending one.

use std::fmt;

use tokio::sync::mpsc;

/// A request to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// SIGINT: an operator at a terminal.
    Interrupt,
    /// SIGTERM: a service manager or container runtime.
    Terminate,
}

impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Interrupt => "SIGINT",
            Self::Terminate => "SIGTERM",
        })
    }
}

/// Where requests to stop arrive. Sending on [`StopRequests::sender`] is a
/// request like any other.
pub struct StopRequests {
    receiver: mpsc::UnboundedReceiver<Signal>,
    sender: mpsc::UnboundedSender<Signal>,
}

impl StopRequests {
    /// Requests that nothing sends: for a daemon that only ends by failing.
    #[must_use]
    pub fn none() -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        Self { receiver, sender }
    }

    /// Where a request is sent, in place of a signal.
    #[must_use]
    pub fn sender(&self) -> mpsc::UnboundedSender<Signal> {
        self.sender.clone()
    }

    /// Takes over SIGINT and SIGTERM: from now on neither ends the process by
    /// itself.
    ///
    /// # Errors
    ///
    /// If the operating system refuses the handlers.
    #[cfg(unix)]
    pub fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let requests = Self::none();
        let sender = requests.sender();
        tokio::spawn(async move {
            loop {
                let signal = tokio::select! {
                    Some(()) = interrupt.recv() => Signal::Interrupt,
                    Some(()) = terminate.recv() => Signal::Terminate,
                    else => return,
                };
                if sender.send(signal).is_err() {
                    return;
                }
            }
        });
        Ok(requests)
    }

    /// Takes over Ctrl-C. Other platforms have no SIGTERM.
    ///
    /// # Errors
    ///
    /// If the operating system refuses the handler.
    #[cfg(not(unix))]
    pub fn install() -> std::io::Result<Self> {
        let requests = Self::none();
        let sender = requests.sender();
        tokio::spawn(async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                if sender.send(Signal::Interrupt).is_err() {
                    return;
                }
            }
        });
        Ok(requests)
    }

    /// The next request, waiting for one.
    pub async fn next(&mut self) -> Signal {
        // `sender` is held, so the channel is never closed.
        self.receiver
            .recv()
            .await
            .expect("StopRequests holds its own sender")
    }

    /// A request that has already arrived, if one has.
    pub fn pending(&mut self) -> Option<Signal> {
        self.receiver.try_recv().ok()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use super::*;

    /// The handler is installed process-wide, so this is the only test that
    /// sends a signal to the test process: SIGTERM would otherwise end it.
    #[tokio::test]
    async fn sigterm_arrives_as_a_request_and_ends_nothing() {
        let mut requests = StopRequests::install().unwrap();
        assert_eq!(requests.pending(), None);

        let status = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());

        let signal = tokio::time::timeout(Duration::from_secs(5), requests.next())
            .await
            .expect("no request arrived");
        assert_eq!(signal, Signal::Terminate);
        assert_eq!(signal.to_string(), "SIGTERM");
    }

    #[tokio::test]
    async fn a_request_that_has_arrived_is_pending_once() {
        let mut requests = StopRequests::none();
        requests.sender().send(Signal::Interrupt).unwrap();
        assert_eq!(requests.pending(), Some(Signal::Interrupt));
        assert_eq!(requests.pending(), None);
    }
}
