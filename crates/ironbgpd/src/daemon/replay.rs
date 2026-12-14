// daemon/replay.rs — Starting the sessions a `StartupGate` held back, and
// letting End-of-RIB go once the controller says its replay is complete.
//
// Only the command processor calls these. It also applies AddPeer and
// RemovePeer, so the peer set cannot change while they run.
//
// ADR-062: End-of-RIB is never sent for an originated table the controller
// has not declared complete. The replay timeout starts the sessions, so that
// they are back within the Restart Time a Graceful Restart peer is counting
// down (RFC 4724 §4.2), but it does not end the wait for `CompleteReplay`:
// with the Forwarding State bit set, End-of-RIB is what makes such a peer
// "immediately remove any routes from the peer that are still marked as
// stale", which would lift every block the controller has yet to replay.

use std::net::IpAddr;

use ironbgp_session::transport::SessionCommand;
use tokio::sync::{RwLock, mpsc};

use ironbgp_session::message::Capability;

use super::{
    DaemonState, capabilities::SpawnConfig, capabilities::peer_session, event_loop::StopSenders,
    startup_gate::ReplayOutcome,
};

impl DaemonState {
    /// The peers whose held sessions are to be started: every configured one
    /// that is not on its way out and not held down by a maximum-prefix limit.
    fn peers_to_start(&self) -> Vec<IpAddr> {
        self.adj_ribs_in
            .keys()
            .copied()
            .filter(|&peer| !self.pending_removal.contains(&peer) && !self.is_max_prefix_held(peer))
            .collect()
    }

    /// What follows from the gate having just opened, apart from the session
    /// commands.
    fn on_startup_gate_opened(&mut self, stop_senders: &StopSenders) -> Vec<Held> {
        // RFC 4724 §4.1's Selection_Deferral_Timer bounds the wait for peers'
        // End-of-RIB, which cannot arrive before the sessions do.
        self.selection_deferral
            .start_timer(std::time::Instant::now());
        crate::metrics::set_sessions_held(false);
        let senders = stop_senders.lock().unwrap();
        self.peers_to_start()
            .into_iter()
            .filter_map(|peer| Some((peer, senders.get(&peer)?.clone())))
            .collect()
    }
}

type Held = (IpAddr, mpsc::Sender<SessionCommand>);

impl DaemonState {
    /// The capabilities of the first OPEN of each of `held`, for sessions the
    /// controller's replay released, where they differ from what the sessions
    /// were spawned with: `forwarding_state_after_crash = "replay"`, whose F
    /// bit depends on how the hold ended (ADR-073's amendment). A session was
    /// spawned while the gate held, so with F as if the replay never came;
    /// one spawned since the release already has these.
    fn first_open_after_replay(
        &self,
        held: Vec<Held>,
        cfg: &SpawnConfig,
    ) -> Vec<(
        IpAddr,
        mpsc::Sender<SessionCommand>,
        Option<Vec<Capability>>,
    )> {
        let differs = cfg.first_open_forwarding.replayed != cfg.first_open_forwarding.otherwise;
        held.into_iter()
            .map(|(peer, session)| {
                let caps = differs
                    .then(|| self.session_peers.get(&peer))
                    .flatten()
                    .map(|peer_cfg| {
                        peer_session(
                            peer_cfg,
                            cfg,
                            self.established_peers.history(peer),
                            self.startup_gate.replay(),
                        )
                        .0
                        .capabilities
                    });
                (peer, session, caps)
            })
            .collect()
    }
}

async fn start(sessions: Vec<Held>) {
    start_with(sessions.into_iter().map(|(p, s)| (p, s, None)).collect()).await;
}

/// Starts each session, first giving it the capabilities of its first OPEN
/// where they are given: on the same channel, so the session has them before
/// it acts on `Start`.
async fn start_with(
    sessions: Vec<(
        IpAddr,
        mpsc::Sender<SessionCommand>,
        Option<Vec<Capability>>,
    )>,
) {
    for (peer, session, caps) in sessions {
        #[cfg(test)]
        let caps = if super::mutants::active(super::mutants::Mutant::ReplayClaimNotGiven) {
            None
        } else {
            caps
        };
        // A closed channel means the session task has died; its `Retired`
        // clears the peer.
        let given = match caps {
            Some(caps) => session.send(SessionCommand::SetCapabilities(caps)).await,
            None => Ok(()),
        };
        if given.is_err() || session.send(SessionCommand::Start).await.is_err() {
            tracing::warn!(%peer, "held BGP session is gone; not started");
        }
    }
}

/// Starts the sessions of a daemon that is not holding them: the last step of
/// startup, after everything the daemon must listen on is bound, so that no
/// connection is attempted by a daemon that then fails to start.
pub(super) async fn start_initial(state: &RwLock<DaemonState>, stop_senders: &StopSenders) {
    let sessions = {
        let s = state.read().await;
        if s.startup_gate.is_holding() {
            // The command processor starts them: `CompleteReplay` or the timeout.
            return;
        }
        let senders = stop_senders.lock().unwrap();
        s.peers_to_start()
            .into_iter()
            .filter_map(|peer| Some((peer, senders.get(&peer)?.clone())))
            .collect()
    };
    start(sessions).await;
}

/// Starts the replay timeout of a daemon that is holding its sessions.
pub(super) async fn begin_holding(state: &RwLock<DaemonState>) -> Option<tokio::time::Instant> {
    let mut s = crate::lock_timing::write_timed(state, "replay_begin").await;
    let now = tokio::time::Instant::now();
    let deadline = s.startup_gate.start_timer(now)?;
    crate::metrics::register_replay_timeouts();
    crate::metrics::set_sessions_held(true);
    crate::metrics::set_replay_incomplete(Some(std::time::Duration::ZERO));
    tracing::info!(
        timeout_secs = (deadline - now).as_secs(),
        daemon_instance_id = %s.instance_id,
        "holding BGP sessions: none is dialled or accepted until CompleteReplay or the \
         replay timeout; End-of-RIB waits for CompleteReplay"
    );
    Some(deadline)
}

/// `CompleteReplay`: starts the held sessions, if they are still held.
pub(super) async fn complete_replay(
    state: &RwLock<DaemonState>,
    stop_senders: &StopSenders,
    cfg: &SpawnConfig,
) -> ReplayOutcome {
    let (outcome, sessions) = {
        let mut s = crate::lock_timing::write_timed(state, "replay_complete").await;
        let withheld = s.startup_gate.withholds_end_of_rib();
        let outcome = s.startup_gate.complete();
        // The controller's table is complete: what the previous processes
        // originated is no longer this speaker's state (RFC 4724 §4.1, "any
        // previously marked stale information MUST be removed"; ADR-073).
        // Here, not in the RPC, so that a caller that goes away does not
        // leave it undone.
        if outcome != ReplayOutcome::NotEnabled
            && let Some(store) = &s.originated_store
        {
            store.replay_completed();
        }
        if withheld && !s.startup_gate.withholds_end_of_rib() {
            crate::metrics::set_replay_incomplete(None);
            s.replay_timed_out.send_replace(None);
        }
        let sessions = if outcome == ReplayOutcome::Released {
            tracing::info!("replay complete: starting BGP sessions");
            let held = s.on_startup_gate_opened(stop_senders);
            s.first_open_after_replay(held, cfg)
        } else {
            if withheld {
                tracing::info!(
                    "replay complete after the replay timeout: sending the End-of-RIB that \
                     was withheld"
                );
                s.release_end_of_rib();
            }
            Vec::new()
        };
        (outcome, sessions)
    };
    start_with(sessions).await;
    outcome
}

/// The replay timeout passed: starts the sessions with whatever has been
/// replayed. End-of-RIB still waits for `CompleteReplay` (ADR-062): the
/// timeout is an alert, not the controller's word that the table is complete.
pub(super) async fn expire_replay_timeout(
    state: &RwLock<DaemonState>,
    stop_senders: &StopSenders,
    cfg: &SpawnConfig,
) {
    let sessions = {
        let mut s = crate::lock_timing::write_timed(state, "replay_timeout").await;
        if !s.startup_gate.expire() {
            return;
        }
        crate::metrics::on_replay_timeout();
        s.replay_timed_out
            .send_replace(Some(tokio::time::Instant::now()));
        let originated = s.rib.originated_routes.len() + s.rib.originated_routes_v6.len();
        tracing::warn!(
            originated,
            "replay timeout passed without CompleteReplay: starting BGP sessions with the \
             routes originated so far; End-of-RIB is withheld until CompleteReplay"
        );
        if cfg.first_open_forwarding.replayed != cfg.first_open_forwarding.otherwise {
            tracing::warn!(
                "forwarding_state_after_crash = \"replay\": the replay did not complete before \
                 the sessions start, so their first OPENs clear the Forwarding State bit, and \
                 peers remove the routes they kept from the previous process"
            );
        }
        s.on_startup_gate_opened(stop_senders)
    };
    start(sessions).await;
}

/// Publishes how long the daemon has waited for `CompleteReplay`, if it is
/// waiting. The heartbeat's, so that the age moves while nothing else does.
pub(super) fn publish_replay_wait(state: &DaemonState) {
    if let Some(since) = state.startup_gate.waiting_since() {
        crate::metrics::set_replay_incomplete(Some(since.elapsed()));
    }
}

/// The replay timeout, or never.
pub(super) async fn replay_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
