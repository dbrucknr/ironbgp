//! The daemon's side of the shutdown ports (`crate::shutdown::coordinator`).
//!
//! # What happens to work in flight
//!
//! Nothing is drained. A daemon that is stopping has no use for work that
//! would only be sent to peers it is about to close, so:
//!
//! - management requests that change state are refused (the gate), and a
//!   peer change already queued is applied before the processor stops;
//! - the event loop stops after the event it is on, so no route is learned,
//!   withdrawn or advertised on account of what happens next;
//! - UPDATEs the event loop had already handed to a session may still be
//!   written ahead of the NOTIFICATION, and none are produced after it;
//! - what peers send meanwhile is read and discarded;
//! - changes waiting for the kernel are discarded when withdrawing and applied
//!   when retaining (`fib::FibManager::finish`).

use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::{StreamExt as _, stream::FuturesUnordered};
use pathvector_session::transport::{NotificationDelivery, SessionCommand, SessionEvent};
use tokio::{
    sync::{RwLock, mpsc, oneshot},
    time::{Instant, timeout_at},
};

use super::{DaemonCommand, DaemonState, event_loop::Events};
use crate::{
    fib::FibManager,
    shutdown::{
        ShutdownMessage, ShutdownMode,
        coordinator::{Closed, Kernel, KernelOutcome, Sessions},
        policy::{closing_commands, reason_for},
    },
};

/// How long to wait for a session to finish when the event loop could not
/// hand over its events, so that nothing says a session has: long enough for
/// a NOTIFICATION to be written to a healthy connection.
const BLIND_WAIT: Duration = Duration::from_millis(250);

type SessionSenders = Mutex<HashMap<IpAddr, mpsc::Sender<SessionCommand>>>;

/// The sessions, and the tasks that would change what they are sent.
pub(super) struct DaemonSessions {
    pub(super) state: Arc<RwLock<DaemonState>>,
    pub(super) sessions: Arc<SessionSenders>,
    /// Inbound connections go to a session through these.
    pub(super) incoming: Arc<RwLock<HashMap<IpAddr, mpsc::Sender<SessionCommand>>>>,
    /// The command processor's queue.
    pub(super) commands: mpsc::Sender<DaemonCommand>,
    /// Asks the event loop to stop and give up its events.
    pub(super) event_loop: Mutex<Option<oneshot::Sender<oneshot::Sender<Events>>>>,
    /// The events, once the loop has handed them over.
    pub(super) events: tokio::sync::Mutex<Option<Events>>,
}

impl Sessions for DaemonSessions {
    async fn quiesce(&self) {
        // No inbound connection reaches a session from here on.
        self.incoming.write().await.clear();

        // No peer is added or removed. Anything already queued is applied
        // first, so the sessions closed below are the ones that exist.
        let (done, applied) = oneshot::channel();
        if self
            .commands
            .send(DaemonCommand::Quiesce(done))
            .await
            .is_ok()
        {
            let _ = applied.await;
        }

        // No further event is processed.
        let request = self.event_loop.lock().unwrap().take();
        if let Some(request) = request {
            let (hand_over, events) = oneshot::channel();
            if request.send(hand_over).is_ok()
                && let Ok(events) = events.await
            {
                *self.events.lock().await = Some(events);
            }
        }
    }

    async fn close(
        &self,
        mode: ShutdownMode,
        message: Option<&ShutdownMessage>,
        until: Instant,
    ) -> Closed {
        let senders: Vec<(IpAddr, mpsc::Sender<SessionCommand>)> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(peer, sender)| (*peer, sender.clone()))
            .collect();
        // A state lock that cannot be had costs the peers' own reasons, not
        // the NOTIFICATIONs.
        let reasons = if let Ok(state) = timeout_at(until, self.state.read()).await {
            state.shutdown_messages.clone()
        } else {
            tracing::warn!("daemon state is locked; peers get the daemon's reason, if any");
            HashMap::new()
        };
        tracing::info!(sessions = senders.len(), %mode, "closing BGP sessions");

        // Every session at once: one that cannot take a command must not
        // delay the others.
        let mut sending: FuturesUnordered<_> = senders
            .into_iter()
            .map(|(peer, sender)| {
                let reason = reason_for(reasons.get(&peer).map(String::as_str), message);
                let commands = closing_commands(mode, reason);
                async move {
                    for command in commands {
                        if sender.send(command).await.is_err() {
                            // The session task is gone: nothing to wait for.
                            return (peer, false);
                        }
                    }
                    (peer, true)
                }
            })
            .collect();

        let (mut closed, mut awaiting) = (0, HashSet::new());
        while let Ok(Some((peer, sent))) = timeout_at(until, sending.next()).await {
            if sent {
                awaiting.insert(peer);
            } else {
                closed += 1;
            }
        }
        let unsent = sending.len();
        drop(sending);

        // A session emits `Retired` once the connection it was closing has
        // written its NOTIFICATION or given up, and says which (RFC 4271 §3
        // assumes a graceful close: what was written before it is delivered).
        let mut events = self.events.lock().await.take();
        let (mut discarded, mut undelivered) = (0_usize, 0_usize);
        if let Some(events) = events.as_mut() {
            while !awaiting.is_empty() {
                match timeout_at(until, events.recv()).await {
                    Ok(Some((peer, SessionEvent::Retired(delivery)))) => {
                        if !awaiting.remove(&peer) {
                            continue;
                        }
                        match delivery {
                            NotificationDelivery::Written | NotificationDelivery::NotOwed => {
                                closed += 1;
                            }
                            NotificationDelivery::NotWritten => {
                                tracing::warn!(%peer, "the NOTIFICATION could not be written");
                                undelivered += 1;
                            }
                        }
                    }
                    Ok(Some(_)) => discarded += 1,
                    Ok(None) | Err(_) => break,
                }
            }
        } else {
            // Nothing can say whether they were written, so none counts as
            // closed: the wait only gives them their chance.
            tracing::warn!(
                "the event loop did not give up its events; sessions are not waited for"
            );
            tokio::time::sleep_until(until.min(Instant::now() + BLIND_WAIT)).await;
        }
        if discarded > 0 {
            tracing::debug!(discarded, "events from sessions discarded while closing");
        }

        let outstanding = awaiting.len() + unsent;
        if outstanding > 0 {
            tracing::error!(
                outstanding,
                "sessions did not finish within the deadline; their peers learn from the \
                 connection closing"
            );
        }
        Closed {
            clean: closed,
            undelivered,
            outstanding,
        }
    }
}

/// The kernel routes, if the daemon installs any.
pub(super) struct KernelRoutes(pub(super) Option<Arc<FibManager>>);

impl Kernel for KernelRoutes {
    async fn finish(&self, mode: ShutdownMode) -> KernelOutcome {
        match &self.0 {
            Some(fib) => fib.finish(mode).await,
            None => match mode {
                ShutdownMode::Retain => KernelOutcome::Retained {
                    routes: 0,
                    unapplied: 0,
                },
                ShutdownMode::Withdraw => KernelOutcome::Withdrawn {
                    removed: 0,
                    failed: 0,
                },
            },
        }
    }
}
