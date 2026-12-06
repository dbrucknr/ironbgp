// daemon/session_restarts.rs — when a peer's dead session task is replaced
// (GH #223, ADR-032).
//
// A session task that ends without being retired has died: it panicked, or
// returned where it should not. The event loop tears the session down as a lost
// connection and records the death here; the command processor, which owns
// session spawning, replaces the task once its delay has passed.
//
// The delay doubles with each death in a row, up to a cap, so that a session
// that dies again on every restart is replaced a few times a minute at first
// and then every few minutes, never in a loop. A replacement that lives for a
// while ends the run.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// How long to wait before replacing a dead session task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RestartBackoff {
    /// The delay after the first death of a run.
    pub(crate) first: Duration,
    /// The longest delay.
    pub(crate) max: Duration,
    /// A death this long after the previous one starts a new run.
    pub(crate) stable_after: Duration,
}

impl RestartBackoff {
    /// The daemon's policy: 1 s, doubling to 5 min; a session that lives
    /// 10 min (twice the cap) starts over.
    pub(crate) const DEFAULT: Self = Self {
        first: Duration::from_secs(1),
        max: Duration::from_secs(300),
        stable_after: Duration::from_secs(600),
    };

    /// The delay after the `deaths`th death in a row (1-based).
    pub(crate) fn delay(&self, deaths: u32) -> Duration {
        let doublings = deaths.saturating_sub(1).min(31);
        self.first
            .checked_mul(1u32 << doublings)
            .map_or(self.max, |d| d.min(self.max))
    }
}

#[derive(Debug, Clone, Copy)]
struct Run {
    /// Deaths in this run.
    deaths: u32,
    last_death: Instant,
    /// When the replacement is due; `None` once it has been spawned.
    due: Option<Instant>,
}

/// What the event loop decided about a death.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Scheduled {
    /// Deaths in a row, this one included.
    pub(crate) deaths: u32,
    /// How long until the replacement is spawned.
    pub(crate) delay: Duration,
}

/// Per-peer runs of session task deaths and the replacements they are owed.
#[derive(Debug)]
pub(crate) struct SessionRestarts {
    backoff: RestartBackoff,
    runs: HashMap<IpAddr, Run>,
    /// Wakes the command processor when a replacement is scheduled.
    wake: Arc<Notify>,
}

impl Default for SessionRestarts {
    fn default() -> Self {
        Self::new(RestartBackoff::DEFAULT)
    }
}

impl SessionRestarts {
    pub(crate) fn new(backoff: RestartBackoff) -> Self {
        Self {
            backoff,
            runs: HashMap::new(),
            wake: Arc::default(),
        }
    }

    /// Replaces the policy, for tests that cannot wait seconds.
    #[cfg(test)]
    pub(crate) fn set_backoff(&mut self, backoff: RestartBackoff) {
        self.backoff = backoff;
    }

    /// What the command processor waits on.
    pub(crate) fn wake(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    /// Records that `peer`'s session task died at `now` and schedules its
    /// replacement.
    pub(crate) fn record_death(&mut self, peer: IpAddr, now: Instant) -> Scheduled {
        let backoff = self.backoff;
        let run = self.runs.entry(peer).or_insert(Run {
            deaths: 0,
            last_death: now,
            due: None,
        });
        if now.saturating_duration_since(run.last_death) >= backoff.stable_after {
            run.deaths = 0;
        }
        run.deaths = run.deaths.saturating_add(1);
        run.last_death = now;
        let delay = backoff.delay(run.deaths);
        run.due = Some(now + delay);
        // A permit is stored if the processor is not waiting yet.
        self.wake.notify_one();
        Scheduled {
            deaths: run.deaths,
            delay,
        }
    }

    /// The earliest replacement still to be spawned.
    pub(crate) fn earliest_due(&self) -> Option<Instant> {
        self.runs.values().filter_map(|r| r.due).min()
    }

    /// The peers whose replacement is due at `now`; each is returned once.
    pub(crate) fn take_due(&mut self, now: Instant) -> Vec<IpAddr> {
        let mut due = Vec::new();
        for (&peer, run) in &mut self.runs {
            if run.due.is_some_and(|at| at <= now) {
                run.due = None;
                due.push(peer);
            }
        }
        due.sort_unstable();
        due
    }

    /// Deaths in the current run of `peer`, 0 if none.
    #[cfg(test)]
    pub(crate) fn deaths(&self, peer: IpAddr) -> u32 {
        self.runs.get(&peer).map_or(0, |r| r.deaths)
    }

    /// Whether `peer` is waiting for a replacement.
    #[cfg(test)]
    pub(crate) fn is_due(&self, peer: IpAddr) -> bool {
        self.runs.get(&peer).is_some_and(|r| r.due.is_some())
    }

    /// Forgets `peer`: it has been removed.
    pub(crate) fn remove(&mut self, peer: IpAddr) {
        self.runs.remove(&peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
    const OTHER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// The schedule ADR-032 states, written out rather than computed.
    #[test]
    fn delays_double_from_one_second_to_five_minutes() {
        let expected = [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300];
        for (n, want) in expected.into_iter().enumerate() {
            let deaths = u32::try_from(n + 1).unwrap();
            assert_eq!(
                RestartBackoff::DEFAULT.delay(deaths),
                secs(want),
                "death {deaths}"
            );
        }
        assert_eq!(RestartBackoff::DEFAULT.delay(u32::MAX), secs(300));
    }

    /// Deaths in a row lengthen the wait; each is due once.
    #[test]
    fn deaths_in_a_row_back_off() {
        let mut restarts = SessionRestarts::default();
        let t0 = Instant::now();
        let first = restarts.record_death(PEER, t0);
        assert_eq!(
            first,
            Scheduled {
                deaths: 1,
                delay: secs(1)
            }
        );
        assert_eq!(restarts.earliest_due(), Some(t0 + secs(1)));
        assert!(restarts.take_due(t0).is_empty(), "due before its delay");
        assert_eq!(restarts.take_due(t0 + secs(1)), vec![PEER]);
        assert!(restarts.take_due(t0 + secs(1)).is_empty(), "due twice");
        assert_eq!(restarts.earliest_due(), None);

        let t1 = t0 + secs(3);
        let second = restarts.record_death(PEER, t1);
        assert_eq!(
            second,
            Scheduled {
                deaths: 2,
                delay: secs(2)
            }
        );
        assert!(restarts.take_due(t1 + secs(1)).is_empty());
        assert_eq!(restarts.take_due(t1 + secs(2)), vec![PEER]);
    }

    /// A replacement that lives for `stable_after` ends the run; one that
    /// dies just before does not.
    #[test]
    fn a_long_lived_replacement_ends_the_run() {
        let mut restarts = SessionRestarts::default();
        let t0 = Instant::now();
        restarts.record_death(PEER, t0);
        // One second short of `stable_after` (600 s).
        let almost = t0 + secs(599);
        assert_eq!(restarts.record_death(PEER, almost).deaths, 2);
        let later = almost + RestartBackoff::DEFAULT.stable_after;
        assert_eq!(
            restarts.record_death(PEER, later),
            Scheduled {
                deaths: 1,
                delay: secs(1)
            }
        );
    }

    /// Runs are per peer, and a removed peer is forgotten.
    #[test]
    fn peers_are_independent_and_removal_forgets() {
        let mut restarts = SessionRestarts::default();
        let t0 = Instant::now();
        restarts.record_death(PEER, t0);
        restarts.record_death(PEER, t0);
        assert_eq!(restarts.record_death(OTHER, t0).deaths, 1);
        restarts.remove(PEER);
        assert_eq!(restarts.deaths(PEER), 0);
        assert_eq!(restarts.take_due(t0 + secs(60)), vec![OTHER]);
    }

    /// The processor is woken even if it was not yet waiting.
    #[tokio::test]
    async fn scheduling_wakes_the_processor() {
        let mut restarts = SessionRestarts::default();
        let wake = restarts.wake();
        restarts.record_death(PEER, Instant::now());
        tokio::time::timeout(Duration::from_secs(1), wake.notified())
            .await
            .expect("the wake-up was lost");
    }
}
