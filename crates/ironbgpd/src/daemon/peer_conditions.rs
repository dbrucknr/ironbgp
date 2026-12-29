//! What is wrong with a configured peer, for `/readyz`, the metrics and the
//! log (ADR-124, #806).
//!
//! A record beside the routing state, with a lock of its own: health is
//! reported from it when the state lock can't be had. It holds facts and when
//! they began. Whether a condition holds is decided when it is asked, from
//! those and the time, so nothing has to run for one to be raised.

use std::collections::{BTreeMap, VecDeque};
use std::net::IpAddr;
use std::num::NonZeroU16;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ironbgp_session::fsm::SendProgress;
use tokio::time::Instant;

/// A peer whose sessions have ended this many times within [`FLAP_WINDOW`] is
/// flapping. Provisional: to be judged in the runs of #286.
pub(crate) const FLAPS: usize = 3;

/// See [`FLAPS`].
pub(crate) const FLAP_WINDOW: Duration = Duration::from_secs(15 * 60);

/// A peer that owes an acknowledgement and has given none for this long has
/// stopped taking what it is sent. Provisional, as [`FLAPS`]. Well above a few
/// retransmissions, and far below the `SendHoldTime` (RFC 9687), which ends the
/// session.
pub(crate) const SILENT_AFTER: Duration = Duration::from_secs(10);

/// A single or urgent change goes ahead of everything else and never waits for a
/// `send_rate_limit`, so one that its session has not taken for this long is
/// late, whatever else is being sent (ADR-126). Provisional, as [`FLAPS`].
pub(crate) const URGENT_WITHIN: Duration = Duration::from_secs(5);

/// Something wrong with one peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeerCondition {
    /// It has had no Established session for `[daemon] peer_down_after`.
    Down,
    /// [`FLAPS`] of its sessions have ended within [`FLAP_WINDOW`].
    Flapping,
    /// It is Established and has acknowledged none of what it was sent for
    /// [`SILENT_AFTER`].
    NotTakingUpdates,
    /// A single or urgent change has waited for [`URGENT_WITHIN`] to be handed to
    /// its session.
    UrgentChangesWaiting,
}

impl PeerCondition {
    pub(crate) const ALL: [Self; 4] = [
        Self::Down,
        Self::Flapping,
        Self::NotTakingUpdates,
        Self::UrgentChangesWaiting,
    ];

    /// The reason code of `/readyz`, and the metric's `condition`.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Down => "peer_down",
            Self::Flapping => "peer_flapping",
            Self::NotTakingUpdates => "peer_not_taking_updates",
            Self::UrgentChangesWaiting => "peer_urgent_changes_waiting",
        }
    }
}

#[derive(Debug, Default)]
struct Record {
    /// Since when it has had no session, although it is meant to have one.
    /// `None` while it has one, and while sessions are held at startup.
    down_since: Option<Instant>,
    /// Whether its session is Established, and then whether the peer still
    /// acknowledges what it is sent on it.
    established: Option<SendProgress>,
    /// Since when the oldest single or urgent change its session is owed has
    /// waited, as of the last turn of the pump.
    urgent_since: Option<Instant>,
    /// When its last sessions ended, oldest first: [`FLAPS`] at most.
    ends: VecDeque<Instant>,
    /// Since when each condition of [`PeerCondition::ALL`] has held, as last
    /// logged.
    said: [Option<Instant>; PeerCondition::ALL.len()],
}

impl Record {
    /// Since when `condition` has held at `now`, if it does: for a peer that is
    /// down, since its session was lost.
    fn since(
        &self,
        condition: PeerCondition,
        down_after: Duration,
        now: Instant,
    ) -> Option<Instant> {
        match condition {
            PeerCondition::Down => self
                .down_since
                .filter(|&since| now.saturating_duration_since(since) >= down_after),
            PeerCondition::Flapping => {
                let oldest = *self.ends.front()?;
                (self.ends.len() == FLAPS && now.saturating_duration_since(oldest) < FLAP_WINDOW)
                    .then_some(oldest)
            }
            PeerCondition::NotTakingUpdates => self
                .established
                .as_ref()?
                .silent_since()
                .filter(|&since| now.saturating_duration_since(since) >= SILENT_AFTER),
            PeerCondition::UrgentChangesWaiting => self
                .urgent_since
                .filter(|&since| now.saturating_duration_since(since) >= URGENT_WITHIN),
        }
    }
}

#[derive(Debug, Default)]
struct Inner {
    /// Sessions may start: false while they are held for a controller's
    /// replay, when having none is no fault.
    started: bool,
    peers: BTreeMap<IpAddr, Record>,
}

/// The record of every configured peer.
#[derive(Debug)]
pub(crate) struct PeerConditions {
    down_after: Duration,
    inner: Mutex<Inner>,
}

/// A condition raised or cleared since the last look.
#[derive(Debug, PartialEq, Eq)]
struct Change {
    peer: IpAddr,
    condition: PeerCondition,
    raised: bool,
    /// How long it has held, or had.
    lasted: Duration,
}

impl PeerConditions {
    pub(crate) fn new(down_after: NonZeroU16, peers: impl IntoIterator<Item = IpAddr>) -> Self {
        Self {
            down_after: Duration::from_secs(down_after.get().into()),
            inner: Mutex::new(Inner {
                started: false,
                peers: peers
                    .into_iter()
                    .map(|peer| (peer, Record::default()))
                    .collect(),
            }),
        }
    }

    /// Sessions may start from now on, so a peer without one is down.
    pub(crate) fn sessions_started(&self) {
        let mut inner = self.lock();
        inner.started = true;
        let now = Instant::now();
        for record in inner.peers.values_mut().filter(|r| r.established.is_none()) {
            record.down_since.get_or_insert(now);
        }
    }

    /// `peer` is configured.
    pub(crate) fn added(&self, peer: IpAddr) {
        let mut inner = self.lock();
        let record = Record {
            down_since: inner.started.then(Instant::now),
            ..Record::default()
        };
        inner.peers.insert(peer, record);
    }

    /// `peer` is configured no longer.
    pub(crate) fn removed(&self, peer: IpAddr) {
        self.lock().peers.remove(&peer);
    }

    /// A session of `peer` is Established, with this `progress`.
    pub(crate) fn established(&self, peer: IpAddr, progress: SendProgress) {
        if let Some(record) = self.lock().peers.get_mut(&peer) {
            record.established = Some(progress);
            record.down_since = None;
        }
    }

    /// The oldest single or urgent change that `peer`'s session is owed waits
    /// `since` then. Kept here, not asked of the queue, so that it can be told
    /// while the state lock is held.
    pub(crate) fn waiting_since(&self, peer: IpAddr, since: Option<std::time::Instant>) {
        if let Some(record) = self.lock().peers.get_mut(&peer) {
            record.urgent_since = since
                .filter(|_| record.established.is_some())
                .map(Instant::from_std);
        }
    }

    /// An Established session of `peer` ended, whoever ended it. A connection
    /// that never got there is none.
    pub(crate) fn ended(&self, peer: IpAddr) {
        let mut inner = self.lock();
        let Some(record) = inner
            .peers
            .get_mut(&peer)
            .filter(|r| r.established.is_some())
        else {
            return;
        };
        let now = Instant::now();
        record.established = None;
        record.urgent_since = None;
        record.down_since = Some(now);
        if record.ends.len() == FLAPS {
            record.ends.pop_front();
        }
        record.ends.push_back(now);
    }

    /// The detail of `condition`'s degraded reason: the peers it holds for.
    pub(crate) fn detail(&self, condition: PeerCondition) -> Option<String> {
        let now = Instant::now();
        let peers: Vec<String> = self
            .lock()
            .peers
            .iter()
            .filter_map(|(peer, record)| {
                let since = record.since(condition, self.down_after, now)?;
                let secs = now.saturating_duration_since(since).as_secs();
                Some(match condition {
                    PeerCondition::Down => format!("{peer} for {secs} s"),
                    PeerCondition::Flapping => {
                        format!("{peer}: {FLAPS} sessions ended in the last {secs} s")
                    }
                    PeerCondition::NotTakingUpdates => {
                        format!("{peer} has acknowledged nothing it was sent for {secs} s")
                    }
                    PeerCondition::UrgentChangesWaiting => {
                        format!("{peer}: a single or urgent change has waited {secs} s to be sent")
                    }
                })
            })
            .collect();
        (!peers.is_empty()).then(|| peers.join(", "))
    }

    /// Publishes every peer's conditions, and logs those raised or cleared
    /// since the last call. From the heartbeat, and not under the state lock:
    /// the log can wait for its reader (ADR-080).
    pub(crate) fn publish(&self) {
        for Change {
            peer,
            condition,
            raised,
            lasted,
        } in self.changes()
        {
            let condition = condition.code();
            let secs = lasted.as_secs();
            if raised {
                tracing::warn!(%peer, condition, for_secs = secs, "peer condition raised");
            } else {
                tracing::info!(%peer, condition, lasted_secs = secs, "peer condition cleared");
            }
        }
    }

    fn changes(&self) -> Vec<Change> {
        let now = Instant::now();
        let mut changes = Vec::new();
        for (&peer, record) in &mut self.lock().peers {
            for (i, condition) in PeerCondition::ALL.into_iter().enumerate() {
                let since = record.since(condition, self.down_after, now);
                crate::metrics::set_peer_condition(peer, condition.code(), since.is_some());
                let (raised, from) = match (record.said[i], since) {
                    (None, Some(since)) => (true, since),
                    (Some(said), None) => (false, said),
                    _ => continue,
                };
                record.said[i] = since;
                changes.push(Change {
                    peer,
                    condition,
                    raised,
                    lasted: now.saturating_duration_since(from),
                });
            }
        }
        changes
    }

    /// Every update leaves the record whole, so a poisoned lock's data is valid.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
    const OTHER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));

    fn conditions(down_after: u16) -> PeerConditions {
        PeerConditions::new(NonZeroU16::new(down_after).unwrap(), [PEER, OTHER])
    }

    async fn pass(secs: u64) {
        tokio::time::advance(Duration::from_secs(secs)).await;
    }

    fn down(c: &PeerConditions) -> Option<String> {
        c.detail(PeerCondition::Down)
    }

    fn flapping(c: &PeerConditions) -> Option<String> {
        c.detail(PeerCondition::Flapping)
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_is_down_only_after_the_configured_time_and_until_it_is_back() {
        let c = conditions(20);
        c.sessions_started();
        c.established(OTHER, SendProgress::default());
        pass(19).await;
        assert_eq!(down(&c), None, "not yet");
        pass(1).await;
        assert_eq!(down(&c).as_deref(), Some("192.0.2.1 for 20 s"), "never up");
        c.established(PEER, SendProgress::default());
        assert_eq!(down(&c), None);
        c.ended(PEER);
        pass(19).await;
        assert_eq!(down(&c), None, "the time runs from the session's end");
        pass(1).await;
        assert_eq!(down(&c).as_deref(), Some("192.0.2.1 for 20 s"));
    }

    /// ADR-062: while sessions are held for a controller's replay, having none
    /// is what was asked for.
    #[tokio::test(start_paused = true)]
    async fn a_held_session_is_not_down() {
        let c = conditions(20);
        c.removed(OTHER);
        c.added(OTHER);
        pass(1000).await;
        assert_eq!(down(&c), None);
        c.sessions_started();
        pass(19).await;
        assert_eq!(down(&c), None, "the time runs from the release");
        pass(1).await;
        assert_eq!(
            down(&c).as_deref(),
            Some("192.0.2.1 for 20 s, 192.0.2.2 for 20 s")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_flaps_from_the_third_end_in_the_window_until_one_is_older() {
        let c = conditions(20);
        c.sessions_started();
        // Ends at 0, 400 and 800 s: all within 900 s until 900 s.
        for wait in [0, 400, 400] {
            assert_eq!(flapping(&c), None, "two ends are not flapping");
            pass(wait).await;
            c.established(PEER, SendProgress::default());
            c.ended(PEER);
            // A connection that fails on the way ends no session.
            c.ended(PEER);
        }
        c.established(PEER, SendProgress::default());
        pass(99).await;
        assert_eq!(
            flapping(&c).as_deref(),
            Some("192.0.2.1: 3 sessions ended in the last 899 s")
        );
        pass(1).await;
        assert_eq!(flapping(&c), None);
        c.ended(PEER);
        assert!(flapping(&c).is_some(), "400, 800 and 900 s");
    }

    #[tokio::test(start_paused = true)]
    async fn a_removed_peer_is_forgotten() {
        let c = conditions(20);
        c.sessions_started();
        for _ in 0..FLAPS {
            c.established(PEER, SendProgress::default());
            c.ended(PEER);
        }
        c.removed(PEER);
        c.removed(OTHER);
        c.ended(PEER);
        pass(20).await;
        assert_eq!((down(&c), flapping(&c)), (None, None));
        c.added(PEER);
        assert_eq!((down(&c), flapping(&c)), (None, None), "it starts anew");
        pass(20).await;
        assert_eq!(down(&c).as_deref(), Some("192.0.2.1 for 20 s"));
    }

    #[tokio::test(start_paused = true)]
    async fn each_change_is_said_once_with_how_long_it_held() {
        let c = conditions(20);
        c.removed(OTHER);
        c.sessions_started();
        assert_eq!(c.changes(), []);
        pass(25).await;
        let change = |raised, secs| Change {
            peer: PEER,
            condition: PeerCondition::Down,
            raised,
            lasted: Duration::from_secs(secs),
        };
        assert_eq!(c.changes(), [change(true, 25)]);
        assert_eq!(c.changes(), []);
        pass(5).await;
        c.established(PEER, SendProgress::default());
        assert_eq!(c.changes(), [change(false, 30)]);
        assert_eq!(c.changes(), []);
    }
}
