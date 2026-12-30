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
//!   written ahead of the NOTIFICATION (or, in `retain` mode for a Graceful
//!   Restart peer without the "N" bit, ahead of the close that replaces it),
//!   and none are produced after it;
//! - prefixes still owed to a session (`daemon::pump`) stay owed: the waits
//!   for room in its queue belong to the event loop and stop with it, so a
//!   dump in progress is abandoned, not finished;
//! - what peers send meanwhile is read and discarded, also after a session
//!   has retired: its connection is drained until the peer ends it, for
//!   every session at once, until a grace before the shutdown deadline
//!   (ADR-058, ADR-075).
//! - changes waiting for the kernel are discarded when withdrawing and applied
//!   when retaining (`fib::FibManager::finish`).

use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::{StreamExt as _, stream::FuturesUnordered};
use ironbgp_session::transport::{CloseDrains, NotificationDelivery, SessionCommand, SessionEvent};
use tokio::{
    sync::{RwLock, mpsc, oneshot},
    time::{Instant, timeout_at},
};

use super::{DaemonCommand, DaemonState, event_loop::Events};
use crate::{
    fib::FibManager,
    shutdown::{
        ShutdownMode,
        coordinator::{Closed, Kernel, KernelOutcome, Sessions},
        policy::{Ending, closing_commands, commands_after_a_loss, reason_for},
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
    /// The connections retired sessions are still closing
    /// ([`DaemonState::close_drains`]).
    pub(super) close_drains: CloseDrains,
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

    async fn close(&self, ending: Ending<'_>, until: Instant) -> Closed {
        let senders: Vec<(IpAddr, mpsc::Sender<SessionCommand>)> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(peer, sender)| (*peer, sender.clone()))
            .collect();
        // A state lock that cannot be had costs the peers' own reasons, not
        // the NOTIFICATIONs. After a loss no reason is sent, and the lock is
        // not asked for.
        let reasons = if ending == Ending::TaskLost {
            Default::default()
        } else if let Ok(state) = timeout_at(until, self.state.read()).await {
            state.shutdown_messages.clone()
        } else {
            tracing::warn!("daemon state is locked; peers get the daemon's reason, if any");
            Default::default()
        };
        tracing::info!(sessions = senders.len(), mode = %ending.mode(), "closing BGP sessions");

        // Every session at once: one that cannot take a command must not
        // delay the others.
        let mut sending: FuturesUnordered<_> = senders
            .into_iter()
            .map(|(peer, sender)| {
                let commands = match ending {
                    Ending::Stop { mode, message } => {
                        closing_commands(mode, reason_for(reasons.get(&peer), message))
                    }
                    Ending::TaskLost => commands_after_a_loss(),
                };
                async move {
                    for command in commands {
                        if sender.send(command).await.is_err() {
                            return (peer, false);
                        }
                    }
                    (peer, true)
                }
            })
            .collect();

        let (mut closed, mut undelivered, mut awaiting) = (0, 0_usize, HashSet::new());
        while let Ok(Some((peer, sent))) = timeout_at(until, sending.next()).await {
            if sent {
                awaiting.insert(peer);
            } else {
                // The session task ended before it took both commands. A task
                // ends only on `Retire` or when every sender is dropped, and
                // one is held here, so it ended on its own, mid-shutdown or
                // before: whatever it reported, or will, is not about this
                // NOTIFICATION, which it never wrote (`Retire` is what has it
                // written). Unknown completion is not success (ADR-017).
                tracing::warn!(%peer, "the session ended before it could be closed");
                undelivered += 1;
            }
        }
        let unsent = sending.len();
        drop(sending);

        // A session emits `Retired` once the connection it was closing has
        // written its NOTIFICATION or given up, and says which (RFC 4271 §3
        // assumes a graceful close: what was written before it is delivered).
        // One closed without a NOTIFICATION (`retain`, Graceful Restart
        // without "N") owed none, and counts as clean once closed.
        let mut events = self.events.lock().await.take();
        let mut discarded = 0_usize;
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
        } else if !awaiting.is_empty() {
            // Nothing can say whether they were written, so none counts as
            // closed: the wait only gives them their chance. With no session
            // to wait for, no events is no fault: the loop has ended by itself
            // once nothing was left that could send it one.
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

        // Their connections are drained until the peers end them; the
        // coordinator waits for that beside the kernel step (`confirm`).
        Closed {
            clean: closed,
            undelivered,
            outstanding,
            unconfirmed: 0,
        }
    }

    fn hold_drains(&self, until: Instant) {
        self.close_drains.hold_until(until);
    }

    /// The retired sessions' connections, those of peers removed earlier among
    /// them, close once their peers have ended them: all at once, by the held
    /// deadline (ADR-058, ADR-075). A session that reported `Retired` handed
    /// its connection over first, so none is missed.
    async fn confirm(&self, until: Instant) -> usize {
        let _ = timeout_at(until, self.close_drains.wait()).await;
        // Read in this order, a drain that expires between the two reads is
        // counted twice rather than not at all. Every drain ends by the held
        // deadline, before `until`, so normally none is still in progress.
        let in_progress = self.close_drains.in_progress();
        let unconfirmed = in_progress + self.close_drains.expired_since_hold();
        if unconfirmed > 0 {
            tracing::warn!(
                unconfirmed,
                "close drain expired, NOTIFICATION delivery not confirmed: peers had not ended \
                 their connections when the shutdown deadline came; what they send next may \
                 have the connections reset"
            );
        }
        unconfirmed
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

#[cfg(test)]
mod tests {
    //! `close()` against sessions whose command channel is lost. ADR-017:
    //! "Anything unknown counts as not done", so a session that could not be
    //! handed its NOTIFICATION and `Retire` must never count as clean,
    //! whatever it reports.

    use std::net::Ipv4Addr;

    use super::*;

    const LOST: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
    const HEALTHY: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));

    fn stop(mode: ShutdownMode) -> Ending<'static> {
        Ending::Stop {
            mode,
            message: None,
        }
    }

    fn daemon_sessions(
        senders: Vec<(IpAddr, mpsc::Sender<SessionCommand>)>,
        events: Events,
    ) -> DaemonSessions {
        let state = DaemonState::new(
            65001,
            Ipv4Addr::new(192, 0, 2, 254),
            None,
            None,
            None,
            &[],
            HashMap::new(),
            vec![],
        );
        let (commands, _) = mpsc::channel(1);
        DaemonSessions {
            state: Arc::new(RwLock::new(state)),
            sessions: Arc::new(Mutex::new(senders.into_iter().collect())),
            incoming: Arc::new(RwLock::new(HashMap::new())),
            commands,
            event_loop: Mutex::new(None),
            events: tokio::sync::Mutex::new(Some(events)),
            close_drains: CloseDrains::new(),
        }
    }

    /// Closes `senders` with no events to be had, as when the event loop ended
    /// before it was asked for them. Returns how it went and how long it took.
    async fn close_without_events(
        senders: Vec<(IpAddr, mpsc::Sender<SessionCommand>)>,
    ) -> (Closed, Duration) {
        let sessions = daemon_sessions(senders, mpsc::channel(1).1);
        *sessions.events.lock().await = None;
        let start = Instant::now();
        let until = start + Duration::from_secs(4);
        let closed = sessions.close(stop(ShutdownMode::Withdraw), until).await;
        (closed, start.elapsed())
    }

    /// A daemon with no sessions: its event loop ends when the command
    /// processor does, the last that could send it an event, and may do so
    /// before it is asked for its events. Nobody is waited for.
    #[tokio::test(start_paused = true)]
    async fn without_sessions_missing_events_cost_no_wait() {
        let (closed, took) = close_without_events(vec![]).await;
        assert_eq!((closed.clean, closed.outstanding), (0, 0));
        assert_eq!(took, Duration::ZERO);
    }

    /// With a session to wait for, missing events are a fault: it is given its
    /// chance to write the NOTIFICATION, and never counted as clean (ADR-017).
    #[tokio::test(start_paused = true)]
    async fn a_session_without_events_gets_its_chance_and_is_not_clean() {
        let (closed, took) = close_without_events(vec![(HEALTHY, healthy())]).await;
        assert_eq!((closed.clean, closed.outstanding), (0, 1));
        assert!(took >= BLIND_WAIT, "{took:?}");
    }

    /// A session whose task has already gone: the first command fails.
    fn gone() -> mpsc::Sender<SessionCommand> {
        let (sender, receiver) = mpsc::channel(4);
        drop(receiver);
        sender
    }

    /// A session whose task takes the NOTIFICATION command and then ends,
    /// so `Retire` cannot be sent.
    fn lost_after_notification() -> mpsc::Sender<SessionCommand> {
        let (sender, mut receiver) = mpsc::channel(1);
        tokio::spawn(async move {
            let first = receiver.recv().await;
            assert!(matches!(
                first,
                Some(SessionCommand::HardStop(_) | SessionCommand::StopForRestart(_))
            ));
            drop(receiver);
        });
        sender
    }

    /// A session that takes both commands; the test queues its `Retired`.
    fn healthy() -> mpsc::Sender<SessionCommand> {
        let (sender, mut receiver) = mpsc::channel(4);
        tokio::spawn(async move { while receiver.recv().await.is_some() {} });
        sender
    }

    async fn close(
        senders: Vec<(IpAddr, mpsc::Sender<SessionCommand>)>,
        queued: Vec<(IpAddr, SessionEvent)>,
        mode: ShutdownMode,
    ) -> Closed {
        let (tx, rx) = mpsc::channel(16);
        for event in queued {
            tx.send(event).await.unwrap();
        }
        let sessions = daemon_sessions(senders, rx);
        sessions
            .close(stop(mode), Instant::now() + Duration::from_secs(2))
            .await
    }

    #[tokio::test]
    async fn a_session_gone_before_the_first_command_is_not_clean() {
        for mode in [ShutdownMode::Withdraw, ShutdownMode::Retain] {
            let closed = close(vec![(LOST, gone())], vec![], mode).await;
            assert_eq!(
                closed,
                Closed {
                    clean: 0,
                    undelivered: 1,
                    outstanding: 0,
                    unconfirmed: 0,
                },
                "{mode}"
            );
        }
    }

    #[tokio::test]
    async fn a_session_lost_between_notification_and_retire_is_not_clean() {
        for mode in [ShutdownMode::Withdraw, ShutdownMode::Retain] {
            let closed = close(vec![(LOST, lost_after_notification())], vec![], mode).await;
            assert_eq!(
                closed,
                Closed {
                    clean: 0,
                    undelivered: 1,
                    outstanding: 0,
                    unconfirmed: 0,
                },
                "{mode}"
            );
        }
    }

    /// Codex's reproduction: the forwarder had already synthesized
    /// `Retired(NotWritten)` for the lost task. It is counted once, as
    /// undelivered, and a healthy session beside it is still clean.
    #[tokio::test]
    async fn an_already_queued_not_written_retirement_is_undelivered() {
        let closed = close(
            vec![(LOST, gone()), (HEALTHY, healthy())],
            vec![
                (
                    LOST,
                    SessionEvent::Retired(NotificationDelivery::NotWritten),
                ),
                (
                    HEALTHY,
                    SessionEvent::Retired(NotificationDelivery::Written),
                ),
            ],
            ShutdownMode::Withdraw,
        )
        .await;
        assert_eq!(
            closed,
            Closed {
                clean: 1,
                undelivered: 1,
                outstanding: 0,
                unconfirmed: 0,
            }
        );
    }

    /// A `Retired(Written)` from a task that never took `Retire` from this
    /// shutdown is about some earlier NOTIFICATION, not this one.
    #[tokio::test]
    async fn a_stale_written_retirement_does_not_make_a_lost_session_clean() {
        let closed = close(
            vec![(LOST, gone())],
            vec![(LOST, SessionEvent::Retired(NotificationDelivery::Written))],
            ShutdownMode::Retain,
        )
        .await;
        assert_eq!(
            closed,
            Closed {
                clean: 0,
                undelivered: 1,
                outstanding: 0,
                unconfirmed: 0,
            }
        );
    }
}
