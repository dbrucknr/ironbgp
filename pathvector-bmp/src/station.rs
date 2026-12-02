//! A BMP monitoring station: accepts connections from monitored routers and
//! keeps a [`RouterMonitor`] for each.
//!
//! The station is the passive party (RFC 7854 §3.2: "The passive party is
//! configured to listen on a particular TCP port and the active party is
//! configured to establish a connection to that port"). It never writes to
//! a router: "No BMP message is ever sent from the monitoring station to the
//! monitored router."

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, PoisonError, RwLock};

use futures::StreamExt;
use tokio::io::AsyncRead;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::codec::FramedRead;

use crate::codec::{BmpCodec, DEFAULT_MAX_MESSAGE_LEN};
use crate::monitor::{Action, Event, RouterMonitor};

/// Station settings.
#[derive(Debug, Clone)]
pub struct StationConfig {
    /// The routers allowed to connect, by address; `None` allows any.
    ///
    /// RFC 7854 §11: "Implementations of this protocol SHOULD require manual
    /// configuration of the monitored and monitoring devices", since without
    /// an authenticated transport "an attacker could masquerade as the
    /// monitored router and trick a monitoring station into accepting false
    /// information". A connection from any other address is closed before
    /// anything is read from it.
    pub allowed_routers: Option<Vec<IpAddr>>,
    /// The longest message accepted; a longer one ends the session.
    pub max_message_len: usize,
}

impl Default for StationConfig {
    fn default() -> Self {
        Self {
            allowed_routers: None,
            max_message_len: DEFAULT_MAX_MESSAGE_LEN,
        }
    }
}

/// What happened at the station.
#[derive(Debug, Clone, PartialEq)]
pub enum StationEvent {
    /// A router connected; its BMP session began.
    Connected {
        /// The router's end of the connection.
        router: SocketAddr,
    },
    /// A connection from an address not in
    /// [`StationConfig::allowed_routers`] was closed.
    Refused {
        /// The peer's end of the connection.
        router: SocketAddr,
    },
    /// A message from a router was applied.
    Message {
        /// The router.
        router: SocketAddr,
        /// What it did.
        event: Event,
    },
    /// A router's BMP session ended and its state was discarded.
    Disconnected {
        /// The router.
        router: SocketAddr,
        /// Why, if not an orderly close or a Termination.
        error: Option<String>,
    },
}

type Routers = Arc<RwLock<HashMap<SocketAddr, RouterMonitor>>>;

/// A BMP monitoring station.
///
/// Cloning gives another handle to the same station.
#[derive(Debug, Clone)]
pub struct Station {
    config: Arc<StationConfig>,
    routers: Routers,
    events: Option<mpsc::Sender<StationEvent>>,
}

impl Station {
    /// A station that reports nothing; read its state with
    /// [`Self::with_router`].
    #[must_use]
    pub fn new(config: StationConfig) -> Self {
        Self {
            config: Arc::new(config),
            routers: Routers::default(),
            events: None,
        }
    }

    /// A station that also sends every [`StationEvent`] to `events`.
    ///
    /// Sending waits while the channel is full, which stops reading from
    /// that router until there is room: a slow consumer slows the router's
    /// stream (its TCP window fills) rather than losing events.
    #[must_use]
    pub fn with_events(config: StationConfig, events: mpsc::Sender<StationEvent>) -> Self {
        Self {
            events: Some(events),
            ..Self::new(config)
        }
    }

    /// The routers with a BMP session open.
    #[must_use]
    pub fn routers(&self) -> Vec<SocketAddr> {
        self.routers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    /// Runs `f` on the state of the router at `router`, if its session is
    /// open.
    ///
    /// The station's state is locked while `f` runs: keep it short.
    pub fn with_router<R>(
        &self,
        router: SocketAddr,
        f: impl FnOnce(&RouterMonitor) -> R,
    ) -> Option<R> {
        self.routers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&router)
            .map(f)
    }

    /// Accepts routers on `listener` until accepting fails, running each BMP
    /// session on its own task.
    ///
    /// # Errors
    ///
    /// The error from `accept`.
    pub async fn serve(&self, listener: TcpListener) -> io::Result<()> {
        loop {
            let (stream, router) = listener.accept().await?;
            if let Some(allowed) = &self.config.allowed_routers
                && !allowed.contains(&router.ip())
            {
                drop(stream);
                self.emit(StationEvent::Refused { router }).await;
                continue;
            }
            let station = self.clone();
            tokio::spawn(async move { station.run_session(router, stream).await });
        }
    }

    /// Runs one BMP session from `io` to its end: the stream closes or
    /// fails, or the router sends a Termination.
    ///
    /// [`Self::serve`] calls this for each connection; call it directly to
    /// read BMP from another transport. The router's state is visible
    /// through [`Self::with_router`] while the session runs and is
    /// discarded when it ends.
    pub async fn run_session<R: AsyncRead + Unpin>(&self, router: SocketAddr, io: R) {
        // Removes the router's state when dropped, so the state goes with the
        // session however the session ends — including this future being
        // cancelled or its task aborted.
        let state = SessionState::open(&self.routers, router);
        self.emit(StationEvent::Connected { router }).await;

        let mut frames = FramedRead::new(io, BmpCodec::new(self.config.max_message_len));
        let mut events = Vec::new();
        let error = loop {
            let frame = match frames.next().await {
                None => break None,
                Some(Err(e)) => break Some(e.to_string()),
                Some(Ok(frame)) => frame,
            };
            let action = match self.lock().get_mut(&router) {
                Some(monitor) => monitor.handle_frame(&frame, &mut events),
                None => break None,
            };
            if action == Action::Close {
                // RFC 7854 §4.5: "the monitoring station MUST close the TCP
                // session after receiving a termination message". Close it,
                // and retire the state, before delivering events: a full
                // event channel must not hold the connection open.
                drop(frames);
                drop(state);
                self.emit_all(router, &mut events).await;
                self.emit(StationEvent::Disconnected {
                    router,
                    error: None,
                })
                .await;
                return;
            }
            self.emit_all(router, &mut events).await;
        };
        drop(frames);
        drop(state);
        self.emit(StationEvent::Disconnected { router, error })
            .await;
    }

    async fn emit_all(&self, router: SocketAddr, events: &mut Vec<Event>) {
        for event in events.drain(..) {
            self.emit(StationEvent::Message { router, event }).await;
        }
    }

    fn lock(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<SocketAddr, RouterMonitor>> {
        self.routers.write().unwrap_or_else(PoisonError::into_inner)
    }

    async fn emit(&self, event: StationEvent) {
        if let Some(tx) = &self.events {
            // A closed receiver means nobody is listening; the station keeps
            // its state regardless.
            let _ = tx.send(event).await;
        }
    }
}

/// A router's entry in the station, held by its session and removed on drop.
struct SessionState {
    routers: Routers,
    router: SocketAddr,
}

impl SessionState {
    fn open(routers: &Routers, router: SocketAddr) -> Self {
        routers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(router, RouterMonitor::new());
        Self {
            routers: Arc::clone(routers),
            router,
        }
    }
}

impl Drop for SessionState {
    fn drop(&mut self) {
        self.routers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.router);
    }
}
